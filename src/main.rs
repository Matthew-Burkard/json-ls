mod features;
mod format;
mod formats;
mod known;
mod parser;
mod refs;
mod schema;
mod server;
mod text;
mod validate;

use std::error::Error;

fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    match std::env::args().nth(1).as_deref() {
        None | Some("--stdio") => {}
        Some("--version") => {
            println!("json-ls {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(other) => return Err(format!("unknown argument: {other}").into()),
    }
    // Schema evaluation recurses, and real schemas nest references deeply.
    let server = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(server::run)?;
    server.join().map_err(|_| "the server panicked")?
}
