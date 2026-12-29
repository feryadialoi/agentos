//! Signs in to an MCP server from the terminal: the browser asks the person
//! and comes back to a port of this computer that is open only meanwhile.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use agentos::config::McpServerEntry;
use agentos_mcp::oauth::{self, OAuthParams};
use axum::extract::{Query, State};
use axum::response::Html;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// So long the person has to sign in.
const PATIENCE: Duration = Duration::from_secs(5 * 60);

pub struct SignIn {
    /// Where the person signs in.
    pub url: String,
    /// What the server sends back with them; another value is not from it.
    state: String,
    params: OAuthParams,
    listener: TcpListener,
}

/// Prepares a sign-in to the server `name`.
pub async fn start(name: &str, entry: &McpServerEntry, workspace: &Path) -> Result<SignIn, String> {
    let server = entry
        .url
        .as_deref()
        .ok_or_else(|| format!("{name} runs on this computer and has no sign-in"))?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await;
    let listener = listener.map_err(|e| format!("could not wait for the browser: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let mut params = oauth::params_for(name, server, workspace, "");
    params.redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let url = oauth::start_login(&params)
        .await
        .map_err(|error| format!("could not sign in to {name}: {error}"))?;
    let page = reqwest::Url::parse(&url).map_err(|e| e.to_string())?;
    // It is opened with the program for its kind, so it must be a web page.
    if !matches!(page.scheme(), "http" | "https") {
        return Err(format!("{name} wants to sign in at {}", page.scheme()));
    }
    let state = page.query_pairs().find(|(key, _)| key == "state");
    let state = state.map(|(_, value)| value.into_owned());
    Ok(SignIn {
        state: state.unwrap_or_default(),
        url,
        params,
        listener,
    })
}

struct Waiting {
    state: String,
    params: OAuthParams,
    done: mpsc::Sender<Result<(), String>>,
}

impl SignIn {
    /// Waits until the person has signed in, or did not.
    pub async fn finish(self) -> Result<(), String> {
        let (done, mut ended) = mpsc::channel(1);
        let waiting = Waiting {
            state: self.state,
            params: self.params,
            done,
        };
        let pages = axum::Router::new()
            .route("/callback", axum::routing::get(back))
            .with_state(std::sync::Arc::new(waiting));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let served = axum::serve(self.listener, pages).with_graceful_shutdown(async {
            let _ = stopped.await;
        });
        let served = tokio::spawn(async move { served.await });
        let result = match tokio::time::timeout(PATIENCE, ended.recv()).await {
            Ok(Some(result)) => result,
            _ => Err("nobody signed in within 5 minutes".into()),
        };
        // The browser still gets its page.
        let _ = stop.send(());
        let abort = served.abort_handle();
        if tokio::time::timeout(Duration::from_secs(2), served)
            .await
            .is_err()
        {
            abort.abort();
        }
        result
    }
}

/// The browser is back.
async fn back(
    State(waiting): State<std::sync::Arc<Waiting>>,
    Query(query): Query<HashMap<String, String>>,
) -> Html<&'static str> {
    let value = |name: &str| query.get(name).map(String::as_str);
    if value("state") != Some(&waiting.state) {
        return Html("This is not the sign-in that AgentOS waits for.");
    }
    let result = match value("code") {
        Some(code) => oauth::complete_login(&waiting.params, code, &waiting.state)
            .await
            .map_err(|error| error.to_string()),
        None => Err(value("error").unwrap_or("it was refused").to_owned()),
    };
    let page = match result {
        Ok(()) => "Signed in. You can close this page and go back to AgentOS.",
        Err(_) => "The sign-in did not work. AgentOS says why.",
    };
    let _ = waiting.done.try_send(result);
    Html(page)
}

/// Opens a web page in the browser of the person.
pub fn open(url: &str) -> std::io::Result<()> {
    let program = match cfg!(target_os = "macos") {
        true => "open",
        false => "xdg-open",
    };
    let mut child = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::routing::{get, post};
    use serde_json::json;

    use super::*;

    /// A server that issues a token for any code.
    async fn server() -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let resource = json!({ "resource": base, "authorization_servers": [base] });
        let issuer = json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
        });
        let pages = axum::Router::new()
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(|| async { Json(resource) }),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(|| async { Json(issuer) }),
            )
            .route(
                "/register",
                post(|| async { Json(json!({ "client_id": "c" })) }),
            )
            .route(
                "/token",
                post(|| async { Json(json!({ "access_token": "t", "token_type": "Bearer" })) }),
            );
        tokio::spawn(async move { axum::serve(listener, pages).await });
        base
    }

    #[tokio::test]
    async fn the_browser_comes_back_with_a_sign_in() {
        let folder = tempfile::tempdir().unwrap();
        let entry = |url: String| McpServerEntry {
            url: Some(url),
            ..McpServerEntry::default()
        };
        let gate = entry(format!("{}/mcp", server().await));
        let begun = start("gate", &gate, folder.path()).await.unwrap();
        let back = begun.params.redirect_uri.clone();
        let state = begun.state.clone();
        assert!(begun.url.contains("/authorize?") && !state.is_empty());
        let waiting = tokio::spawn(begun.finish());
        let page = |query: String| reqwest::get(format!("{back}?{query}"));
        // Another page of the browser cannot end it.
        page("code=x&state=other".into()).await.unwrap();
        assert!(!waiting.is_finished());
        let said = page(format!("code=x&state={state}")).await.unwrap();
        assert!(said.text().await.unwrap().starts_with("Signed in"));
        waiting.await.unwrap().unwrap();

        // The entry uses it, and one with its name but another server not.
        let uses = |entry: &McpServerEntry| {
            let runtime = agentos::mcp_registration::oauth_runtime_for;
            runtime("gate", entry, folder.path()).unwrap().is_some()
        };
        assert!(uses(&gate));
        assert!(!uses(&entry("https://elsewhere.example/mcp".into())));

        let refused = start("gate", &gate, folder.path()).await.unwrap();
        let back = refused.params.redirect_uri.clone();
        let query = format!("error=access_denied&state={}", refused.state);
        let waiting = tokio::spawn(refused.finish());
        reqwest::get(format!("{back}?{query}")).await.unwrap();
        assert_eq!(waiting.await.unwrap(), Err("access_denied".into()));
    }
}
