use falkorsemantic_http::{Config, Endpoint};

/// Translating the deepest accepted query needs more than Tokio's default of
/// 2 MiB. This is the usual stack of a main thread, where the module runs.
const THREAD_STACK: usize = 8 * 1024 * 1024;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK)
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("Usage: falkorsemantic-http <config.json>")?;
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    let (bind, has_tls) = (config.bind, config.tls.is_some());
    let endpoint = Endpoint::new(config)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    if !has_tls && !bind.ip().is_loopback() {
        eprintln!(
            "warning: listening on non-loopback address {bind} without TLS; \
             configure `tls` or put an HTTPS reverse proxy in front of it"
        );
    }
    let scheme = if has_tls { "https" } else { "http" };
    eprintln!(
        "SPARQL endpoint listening on {scheme}://{}",
        listener.local_addr()?
    );
    endpoint
        .serve(listener, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
