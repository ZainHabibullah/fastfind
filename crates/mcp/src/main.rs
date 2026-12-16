//! `fastfind-mcp`: fastfind as a Model Context Protocol server (SPEC.md §21).
//!
//! An MCP client (Claude Desktop, Claude Code, …) starts this program and
//! talks JSON-RPC 2.0 to it over stdin/stdout, one message per line. It offers
//! two read-only tools: `search_files` (fastfind queries over the saved
//! index) and `index_status`. Nothing is written, opened or run: the server
//! only reads the index files and, for the rows it returns, file sizes and
//! dates. Logs go to stderr; stdout carries protocol messages only.

mod server;

use std::io::{BufRead, Write};

use anyhow::Result;

fn main() -> Result<()> {
    let verbose = std::env::args()
        .skip(1)
        .any(|a| a == "-v" || a == "--verbose");
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(if verbose { "debug" } else { "warn" })
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();

    let server = server::Server::from_disk();
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut line = String::new();
    let mut input = stdin.lock();
    loop {
        line.clear();
        // A client line is bounded by what it sends; a line over 1 MiB is not
        // a message this server could accept, so it is refused unread.
        let n = read_line_limited(&mut input, &mut line, server::MAX_MESSAGE_BYTES)?;
        if n == 0 {
            break; // the client closed stdin: shut down
        }
        if let Some(reply) = server.handle_line(&line) {
            let mut out = stdout.lock();
            out.write_all(reply.as_bytes())?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Reads one line into `buf`. A line longer than `limit` bytes is consumed and
/// replaced by an empty object, which the server answers with an error.
/// Returns the number of bytes read (0 at end of input).
fn read_line_limited(input: &mut impl BufRead, buf: &mut String, limit: usize) -> Result<usize> {
    let mut bytes = Vec::new();
    let mut total = 0usize;
    let mut too_long = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        total += take;
        if !too_long {
            if bytes.len() + take > limit {
                too_long = true;
                bytes.clear();
            } else {
                bytes.extend_from_slice(&chunk[..take]);
            }
        }
        input.consume(take);
        if done {
            break;
        }
    }
    if too_long {
        buf.push_str(server::OVERSIZED);
    } else {
        buf.push_str(&String::from_utf8_lossy(&bytes));
    }
    Ok(total)
}
