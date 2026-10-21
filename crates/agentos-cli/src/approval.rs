//! Interactive terminal approval handler.

use agentos_core::permission::{ApprovalHandler, PermissionRequest};
use async_trait::async_trait;

/// Prompts the human operator for approval on `ask` decisions.
#[derive(Default)]
pub struct InteractiveApproval;

#[async_trait]
impl ApprovalHandler for InteractiveApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        let input = serde_json::to_string(&request.input).unwrap_or_else(|_| "{}".into());
        let prompt = format!(
            "[approve] {} ({})\n  args: {}\napprove? [y/N] ",
            request.tool,
            match request.side_effect {
                agentos_core::tool::SideEffect::ReadOnly => "read-only",
                agentos_core::tool::SideEffect::MutatesWorkspace => "mutates workspace",
                agentos_core::tool::SideEffect::ExternalProcess => "external process",
                agentos_core::tool::SideEffect::Network => "network",
            },
            if input.len() > 300 {
                format!("{}…", &input[..300.min(input.len())])
            } else {
                input
            }
        );

        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            {
                let mut out = std::io::stdout();
                let _ = writeln!(out, "\n{prompt}");
                let _ = out.flush();
            }
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(_) => {
                    let answer = line.trim().to_ascii_lowercase();
                    answer == "y" || answer == "yes"
                }
                Err(_) => false,
            }
        })
        .await
        .unwrap_or(false)
    }
}
