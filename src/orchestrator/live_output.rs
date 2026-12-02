//! A run's outputs written to live outputs (13.2 §Live outputs).
//!
//! A run may give one of its plan's outputs a live output reference — the
//! output's selector record, labelled with its reference — in place of
//! keeping what the output holds. That output is then a call of the live
//! output's `opened_by` cap: its main input is what the output was of, as a
//! stream, pipelined from the route as any streaming step is, and the
//! argument that takes the reference is given the selector record. The call
//! gives `media:void`, so the run keeps nothing for that output; its stream
//! ending, by its source's end or by a stop, closes the output, and a failed
//! output fails the run at that step.

use std::collections::HashMap;

use crate::cap::registry::FabricRegistry;
use crate::planner::{
    derive_output_media_urn, ArgumentBinding, ArgumentBindings, EdgeType, ExecutionNodeType,
    MachineNode, MachinePlan, MachinePlanEdge,
};

use super::executor::ExecutionError;

/// The live output a run writes one of its plan's outputs to.
#[derive(Debug, Clone)]
pub struct LiveOutputBinding {
    /// The live output's reference: a live media URN the fabric defines with
    /// `metadata.direction = "out"`.
    pub reference_urn: String,
    /// Its selector record: which output, and how it is opened.
    pub selector: Vec<u8>,
}

/// `plan` with each output `bindings` names written to its live output: the
/// plan `Output` node is replaced by a call of the output's `opened_by` cap,
/// fed from what the output was of, given the selector record under the
/// argument that takes the reference. The run's argument ledger is made from
/// the plan this returns.
///
/// Refused, naming the output: a binding of no plan output; a reference that
/// is no live output of the fabric; an output whose media is not inside the
/// live output's content; an opener that does not stream its main input, or
/// takes no argument the reference is; a selector that is no selector record.
pub async fn bind_live_outputs(
    plan: &MachinePlan,
    registry: &FabricRegistry,
    bindings: &HashMap<String, LiveOutputBinding>,
) -> Result<MachinePlan, ExecutionError> {
    let mut bound = plan.clone();
    let mut outputs: Vec<(&String, &LiveOutputBinding)> = bindings.iter().collect();
    outputs.sort_by(|a, b| a.0.cmp(b.0));
    for (output_id, binding) in outputs {
        let refused = |why: String| {
            ExecutionError::HostError(format!(
                "output '{output_id}' cannot be written to live output '{}': {why}",
                binding.reference_urn
            ))
        };
        let source_node = match bound.nodes.get(output_id).map(|node| &node.node_type) {
            Some(ExecutionNodeType::Output { source_node, .. }) => source_node.clone(),
            Some(_) => return Err(refused("it is no output of the plan".to_string())),
            None => return Err(refused("the plan has no such node".to_string())),
        };
        let reference = crate::MediaUrn::from_string(&binding.reference_urn)
            .map_err(|e| refused(format!("the reference is no media URN: {e}")))?;
        let content = registry
            .live_output_defs()
            .await
            .map_err(|e| refused(e.to_string()))?
            .into_iter()
            .find_map(|(urn, content, _)| {
                crate::MediaUrn::from_string(&urn)
                    .is_ok_and(|urn| urn.is_equivalent(&reference))
                    .then_some(content)
            })
            .ok_or_else(|| refused("the fabric defines no live output of that reference".to_string()))?;
        let content = crate::MediaUrn::from_string(&content)
            .map_err(|e| refused(format!("its content '{content}' is no media URN: {e}")))?;
        let given = derive_output_media_urn(&bound, output_id)
            .map_err(|e| e.to_string())
            .and_then(|urn| crate::MediaUrn::from_string(&urn).map_err(|e| e.to_string()))
            .map_err(|e| refused(format!("what the output holds cannot be derived: {e}")))?;
        if !given.satisfies(&content) {
            return Err(refused(format!(
                "the output holds '{given}', which is not inside the content '{content}' the live \
                 output takes"
            )));
        }
        let opener = registry
            .live_output_opened_by(&reference)
            .await
            .map_err(|e| refused(e.to_string()))?
            .ok_or_else(|| refused("the fabric defines no live output of that reference".to_string()))?;
        let main_input = crate::MediaUrn::from_string(opener.urn.in_spec())
            .map_err(|e| refused(format!("its opener's input is no media URN: {e}")))?;
        let streams = opener.args.iter().any(|arg| {
            arg.streaming
                && crate::MediaUrn::from_string(arg.stream_urn()).is_ok_and(|urn| urn.is_equivalent(&main_input))
        });
        if !streams {
            return Err(refused(format!(
                "its opener '{}' does not take its main input as a stream (streaming = true)",
                opener.urn
            )));
        }
        let mut reference_args = Vec::new();
        for arg in &opener.args {
            let arg_urn = crate::MediaUrn::from_string(&arg.media_urn)
                .map_err(|e| refused(format!("its opener's argument '{}' is no media URN: {e}", arg.media_urn)))?;
            if !arg_urn.is_equivalent(&main_input) && arg_urn.accepts(&reference) {
                reference_args.push(arg.media_urn.clone());
            }
        }
        let reference_arg = match reference_args.as_slice() {
            [one] => one.clone(),
            [] => {
                return Err(refused(format!(
                    "its opener '{}' takes no argument the reference is",
                    opener.urn
                )))
            }
            several => {
                return Err(refused(format!(
                    "its opener '{}' takes the reference as each of {several:?}",
                    opener.urn
                )))
            }
        };
        crate::bifaci::live_feed::LiveFeedSelector::parse(&binding.selector)
            .map_err(|e| refused(e.to_string()))?;
        let selector: serde_json::Value = if String::from_utf8_lossy(&binding.selector).trim().is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            serde_json::from_slice(&binding.selector).map_err(|e| refused(format!("its selector: {e}")))?
        };

        bound.nodes.remove(output_id);
        bound.output_nodes.retain(|node| node != output_id);
        bound.edges.retain(|edge| &edge.to_node != output_id);
        let opener_node = format!("live_output_{output_id}");
        if bound.nodes.contains_key(&opener_node) {
            return Err(refused(format!("the plan already has a node '{opener_node}'")));
        }
        let mut arguments = ArgumentBindings::new();
        arguments.add(reference_arg, ArgumentBinding::Literal { value: selector });
        bound.add_node(MachineNode::cap_with_bindings(&opener_node, &opener.urn.to_string(), arguments));
        bound.add_edge(MachinePlanEdge {
            from_node: source_node,
            to_node: opener_node,
            edge_type: EdgeType::Direct,
        });
    }
    bound
        .validate()
        .map_err(|e| ExecutionError::HostError(format!("the plan with its live outputs is not valid: {e}")))?;
    Ok(bound)
}
