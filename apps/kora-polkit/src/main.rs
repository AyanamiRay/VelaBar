//! Standalone binary shim forwarding to the shared library CLI entrypoint.

#![forbid(unsafe_code)]

fn main() -> anyhow::Result<()> {
    kora_polkit::cli::run_cli()
}
