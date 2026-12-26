use falkorsemantic_http::{Config, Endpoint};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("Usage: falkorsemantic-http <config.json>")?;
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    let bind = config.bind;
    let endpoint = Endpoint::new(config)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    if !bind.ip().is_loopback() {
        eprintln!(
            "warning: listening on non-loopback address {bind} without TLS; \
             put an HTTPS reverse proxy in front of it"
        );
    }
    eprintln!("SPARQL endpoint listening on {}", listener.local_addr()?);
    endpoint
        .serve(listener, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
