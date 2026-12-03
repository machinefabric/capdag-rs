#!/usr/bin/env python3
"""A cartridge that stamps its own name on the text it is given.

It serves one cap, `stamp-test`, which no fabric defines, over prose, a type the
fabric publishes, as a development cartridge's caps must: the text on its input
comes back as `<name>:<text>`. The test installs two copies under different
names, so two installed cartridges serve the same cap, and the name on the
output says which of them a call was routed to. The test writes the name into
each copy in place of `__STAMPER_NAME__`.
"""

from capdag.bifaci.cartridge_runtime import CartridgeRuntime, Request, WET_KEY_REQUEST
from capdag.bifaci.manifest import CapManifest, default_group
from capdag.cap.definition import Cap, CapArg, CapOutput, PositionSource, StdinSource
from capdag.standard.caps import identity_cap
from capdag.urn.cap_urn import CapUrn, CapUrnBuilder
from ops import DryContext, Op, OpMetadata, WetContext

NAME = "__STAMPER_NAME__"

IN_MEDIA = "media:enc=utf8;text=prose"
OUT_MEDIA = "media:enc=utf8;text=prose"


def _cap_urn() -> CapUrn:
    return CapUrnBuilder().marker("stamp-test").in_spec(IN_MEDIA).out_spec(OUT_MEDIA).build()


CAP_URN: str = _cap_urn().to_string()


class StampOp(Op):
    async def perform(self, dry: DryContext, wet: WetContext) -> None:
        req: Request = wet.get_required(WET_KEY_REQUEST)
        text = req.take_input().collect_all_bytes().decode("utf-8")
        emitter = req.emitter()
        emitter.start(False)
        emitter.emit_cbor(f"{NAME}:{text}")

    def metadata(self) -> OpMetadata:
        return OpMetadata.builder("StampOp").description("Stamps the cartridge's name on its input").build()


def build_manifest() -> CapManifest:
    cap = Cap(_cap_urn(), "stamp-test", ["stamp-test"])
    cap.cap_description = "Stamp the cartridge's name on the text."
    cap.args = [
        CapArg(
            media_urn=IN_MEDIA,
            name="text",
            required=True,
            sources=[StdinSource(IN_MEDIA), PositionSource(0)],
            arg_description="UTF-8 text to stamp.",
        )
    ]
    cap.add_output(CapOutput(media_urn=OUT_MEDIA, name="stamped", output_description="`<name>:<text>`."))
    return CapManifest(
        name=NAME,
        version="0.1.0",
        channel="nightly",
        registry_url=None,
        description="Stamps its name on text (test cartridge).",
        cap_groups=[default_group([identity_cap(), cap])],
    )


def main() -> None:
    runtime = CartridgeRuntime.with_manifest(build_manifest())
    runtime.register_op_type(CAP_URN, StampOp)
    runtime.run()


if __name__ == "__main__":
    main()
