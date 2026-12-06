//! The `capdag` command: find capabilities, run them on files, and plan and
//! run machines of them — capdag-tuikit's command line, on the engine.

fn main() {
    // Before the runtime starts any thread: the cartridges this process starts
    // inherit its environment, and it is written only here.
    if let Err(error) = capdag_cli::engine::bind_cartridge_caches() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: the command's runtime could not start: {error}");
            std::process::exit(1);
        }
    };
    let host = std::sync::Arc::new(capdag_cli::engine::EngineHost::new());
    std::process::exit(runtime.block_on(capdag_tuikit::cli::run(host)));
}
