//! Standalone binary shim forwarding to the shared library CLI entrypoint.

#![forbid(unsafe_code)]

fn main() -> anyhow::Result<()> {
    kora_launch::cli::run_cli()
}
