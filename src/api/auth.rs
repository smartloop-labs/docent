//! Signing in and out of the platform, through the agent: it keeps the
//! tokens, and docent only ever asks it who's signed in.

use reqwest::blocking::Client;

use crate::{api_url, error_message, request_json};

/// Who's signed in: `Name <email>`, or the email alone; `None` when no one
/// is, or the agent can't say.
pub fn account(client: &Client) -> Option<String> {
    status(client).ok().flatten()
}

/// Who's signed in, as [`account`] gives it, or `None` when no one is; an
/// error when the agent can't say, which isn't the same as signed out.
pub fn status(client: &Client) -> Result<Option<String>, String> {
    let status = request_json(client, format!("{}/auth/status", api_url()), "read sign-in status")?;
    let user = &status["user"];
    Ok(user["email"].as_str().map(|email| match user["name"].as_str() {
        Some(name) if !name.is_empty() => format!("{} <{}>", name, email),
        _ => email.to_string(),
    }))
}

/// Send `token` to the agent as a developer token, the kind meant for the
/// CLI and scripts. Returns "Logged in as …" for the user it resolves to.
pub fn login(client: &Client, token: &str) -> Result<String, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("No token given".to_string());
    }

    let response = client
        .post(format!("{}/auth/token", api_url()))
        .json(&serde_json::json!({ "token": token, "type": "developer_token" }))
        .send()
        .map_err(|e| format!("Failed to log in: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("log in", response));
    }

    let status: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse response as JSON: {}", e))?;

    // The agent resolves the user with the token; no user means the platform
    // refused it.
    match logged_in_as(&status) {
        Some(who) => Ok(who),
        None => {
            let _ = client
                .delete(format!("{}/auth/token?type=developer_token", api_url()))
                .send();
            Err("The token was not accepted".to_string())
        }
    }
}

/// "Logged in as …" for the user an `/auth/status` reply names.
fn logged_in_as(status: &serde_json::Value) -> Option<String> {
    let email = status["user"]["email"].as_str()?;
    Some(match status["user"]["name"].as_str() {
        Some(name) if !name.is_empty() => format!("Logged in as {} <{}>", name, email),
        _ => format!("Logged in as {}", email),
    })
}

/// "… ; log out first" when the agent already has a signed-in user.
fn already_signed_in(client: &Client) -> Result<Option<String>, String> {
    let status = request_json(client, format!("{}/auth/status", api_url()), "read sign-in status")?;
    if status["has_access_token"].as_bool().unwrap_or_default() {
        if let Some(who) = logged_in_as(&status) {
            return Ok(Some(format!("{}; log out first to switch accounts", who)));
        }
    }
    Ok(None)
}

/// What the platform knows Docent Code by; the approval page names it.
const DEVICE_CLIENT_ID: &str = "docent-code";

/// Sign in with a code (RFC 8628), the one way `/login` signs in: the agent
/// asks the platform for a code, `on_code` shows it with the page to enter
/// it on (from any device), and the agent collects the tokens once it's
/// approved. Docent only ever talks to the agent.
pub fn device_login(client: &Client, on_code: impl FnOnce(&str, &str)) -> Result<String, String> {
    if let Some(who) = already_signed_in(client)? {
        return Ok(who);
    }

    let response = client
        .post(format!("{}/auth/device", api_url()))
        .json(&serde_json::json!({ "client_id": DEVICE_CLIENT_ID }))
        .send()
        .map_err(|e| format!("Failed to start sign-in: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("start sign-in", response));
    }
    let started: serde_json::Value = response
        .json()
        .map_err(|e| format!("Failed to parse response as JSON: {}", e))?;
    let code = started["user_code"].as_str().unwrap_or_default();
    let url = started["verification_uri_complete"]
        .as_str()
        .or_else(|| started["verification_uri"].as_str())
        .unwrap_or_default();
    on_code(code, url);

    // The agent gives up at the platform's deadline; a little longer here
    // so its verdict, not this timeout, is what's reported.
    let expires_in = started["expires_in"].as_u64().unwrap_or(600);
    let deadline = std::time::Duration::from_secs(expires_in + 10);
    let polling = std::time::Instant::now();
    while polling.elapsed() < deadline {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let Ok(status) = request_json(client, format!("{}/auth/device", api_url()), "read sign-in status") else {
            continue;
        };
        match device_outcome(&status, code) {
            None => continue,
            Some(Err(e)) => return Err(e),
            Some(Ok(())) => {
                let status = request_json(client, format!("{}/auth/status", api_url()), "read sign-in status")?;
                return Ok(logged_in_as(&status).unwrap_or_else(|| "Logged in".to_string()));
            }
        }
    }
    Err("Timed out waiting for the code to be approved".to_string())
}

/// How the device sign-in for `code` has ended, by what the agent reports,
/// or None while it's still waiting for approval. The agent runs one at a
/// time, so a different code means another sign-in took this one's place.
fn device_outcome(status: &serde_json::Value, code: &str) -> Option<Result<(), String>> {
    if status["user_code"].as_str().is_some_and(|c| c != code) {
        return Some(Err("Sign-in was replaced by another one".to_string()));
    }
    match status["status"].as_str().unwrap_or_default() {
        "pending" => None,
        "approved" => Some(Ok(())),
        "denied" => Some(Err("Sign-in was denied".to_string())),
        "expired" => Some(Err("The code expired before it was approved; /login to try again".to_string())),
        "failed" => Some(Err(format!(
            "Sign-in failed: {}",
            status["message"].as_str().unwrap_or("the platform refused it")
        ))),
        // Cancelled: a sign-out, or another sign-in started in its place.
        _ => Some(Err("Sign-in was cancelled".to_string())),
    }
}

pub fn logout(client: &Client) -> Result<(), String> {
    let response = client
        .delete(format!("{}/auth/token", api_url()))
        .send()
        .map_err(|e| format!("Failed to log out: {}", e))?;
    if !response.status().is_success() {
        return Err(error_message("log out", response));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn device_sign_in_outcomes() {
        let outcome = |status: &str| super::device_outcome(&serde_json::json!({"status": status, "user_code": "BCDF-GHJK"}), "BCDF-GHJK");
        assert_eq!(outcome("pending"), None);
        assert_eq!(outcome("approved"), Some(Ok(())));
        assert_eq!(outcome("denied"), Some(Err("Sign-in was denied".to_string())));
        assert!(matches!(outcome("expired"), Some(Err(e)) if e.contains("expired")));
        assert_eq!(
            super::device_outcome(
                &serde_json::json!({"status": "failed", "user_code": "BCDF-GHJK", "message": "Unknown device_code."}),
                "BCDF-GHJK"
            ),
            Some(Err("Sign-in failed: Unknown device_code.".to_string()))
        );
        assert!(matches!(super::device_outcome(&serde_json::json!({"status": "none"}), "BCDF-GHJK"), Some(Err(e)) if e.contains("cancelled")));
        // Another /login started a new code: this one won't be approved.
        assert!(matches!(
            super::device_outcome(&serde_json::json!({"status": "pending", "user_code": "XVJH-MZFF"}), "BCDF-GHJK"),
            Some(Err(e)) if e.contains("replaced")
        ));
    }
}
