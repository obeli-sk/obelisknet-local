//! Serves a database file: `cargo run --example serve -- <file> [port]`.
use obelisknet_sql::{Database, Options};

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| "app.sqlite".into());
    let port = args.next().unwrap_or_else(|| "9198".into());
    let db = Database::open(Options::new(path), None)?;
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;
    println!("http://{}", listener.local_addr()?);
    obelisknet_sql::serve(listener, db).await
}
