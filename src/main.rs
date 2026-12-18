//! Nutgram LSP: a language server for the Nutgram Telegram bot framework.

mod context;
mod diagnostics;
mod features;
mod index;
mod laravel;
mod lexer;
mod line_index;
mod nutgram;
mod php;
mod server;
mod types;

#[cfg(test)]
mod tests;

use tower_lsp_server::{LspService, Server};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nutgram-lsp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "nutgram-lsp {}\nLanguage server for the Nutgram Telegram bot framework.\n\nUsage: nutgram-lsp [--stdio]\n\nThe server talks the Language Server Protocol over stdin/stdout.",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let (service, socket) = LspService::new(server::Backend::new);
    Server::new(stdin, stdout, socket).serve(service).await;
}
