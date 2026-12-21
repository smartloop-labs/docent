//! The account's smartloop workspaces, for `/workspace`: each its own agent
//! in the cloud at `https://<hash>.smartloop.ai`, made with `t5m workspace
//! new` and started with `t5m up`. Read from the platform
//! (`GET /v1/workspaces`) under the account's token.

use reqwest::blocking::Client;

#[derive(Clone, Debug, PartialEq)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The account's default: t5m and Studio use it unless told which.
    pub default: bool,
    /// Its address; `None` where the platform makes none.
    pub url: Option<String>,
    /// Whether the address answers yet.
    pub url_ready: bool,
    /// Its sandbox: `running`, `pending`, `paused`, `failed`, or `None` for none.
    pub status: Option<String>,
    /// The base (decision) model its sandbox uses; `None` for slp's default.
    pub base_model: Option<String>,
    /// The embedding GGUF its sandbox uses; `None` for slp's default.
    pub embedding_model: Option<String>,
}

impl Workspace {
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let text = |k: &str| v[k].as_str().map(str::to_string);
        Some(Workspace {
            id: text("id")?,
            name: text("name")?,
            description: text("description").unwrap_or_default(),
            default: v["default"].as_bool().unwrap_or(false),
            url: text("url").filter(|u| !u.is_empty()),
            url_ready: v["url_ready"].as_bool().unwrap_or(false),
            status: text("status"),
            base_model: text("base_model").filter(|m| !m.is_empty()),
            embedding_model: text("embedding_model").filter(|m| !m.is_empty()),
        })
    }

    /// Names no models of its own: slp's defaults.
    pub fn no_models(&self) -> bool {
        self.base_model.is_none() && self.embedding_model.is_none()
    }

    /// Its agent can be talked to now: running, at an address that answers.
    pub fn usable(&self) -> bool {
        self.url.is_some() && self.url_ready && self.status.as_deref() == Some("running")
    }

    /// Why it can't be used yet, with how to change that.
    pub fn why_not(&self) -> String {
        match (self.status.as_deref(), &self.url) {
            (_, None) => format!("Workspace {} has no address", self.name),
            (Some("running"), _) => format!("Workspace {} is still setting up its address; try again in a minute", self.name),
            (Some("pending"), _) => format!("Workspace {} is starting; try again in a minute", self.name),
            (Some(status), _) => format!("Workspace {} is {status}; start it with: t5m up -w {}", self.name, self.name),
            (None, _) => format!("Workspace {} isn't running; start it with: t5m up -w {}", self.name, self.name),
        }
    }
}

pub fn fetch(client: &Client) -> Result<Vec<Workspace>, String> {
    let reply = crate::usage::platform_get(client, "/v1/workspaces")?;
    Ok(reply["workspaces"].as_array().map(|list| list.iter().filter_map(Workspace::from_json).collect()).unwrap_or_default())
}

/// The models this Docent sets its agent up with (`.cargo/config.toml`, or
/// the environment): base model, embedding GGUF.
pub fn our_models() -> (Option<String>, String) {
    (crate::framework::base_model(), crate::framework::embedding_model())
}

/// Store this Docent's models on `ws` when it names none, so its sandbox
/// sets up with the same ones as the agent here. The workspace as it is
/// then; a workspace that names its own is left as it is.
pub fn adopt_models(client: &Client, ws: &Workspace) -> Result<Workspace, String> {
    if !ws.no_models() {
        return Ok(ws.clone());
    }
    let (base, embedding) = our_models();
    let body = serde_json::json!({ "base_model": base, "embedding_model": embedding });
    let reply = crate::usage::platform_patch(client, &format!("/v1/workspaces/{}", ws.id), body)?;
    Workspace::from_json(&reply["workspace"]).ok_or_else(|| "smartloop answered without the workspace".to_string())
}

/// The workspace this CLI talks to now, by name, when `/workspace` chose it.
pub fn current() -> Option<String> {
    if std::env::var("SMARTLOOP_API_URL").is_ok() {
        return None;
    }
    crate::remote::get()?.workspace
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_workspace_as_the_platform_lists_it() {
        let v = serde_json::json!({
            "id": "w1", "name": "research", "description": "Long runs", "default": true,
            "url": "https://abc.smartloop.ai", "url_ready": true, "status": "running",
            "created_at": "2026-12-20T00:00:00.000Z"
        });
        let ws = Workspace::from_json(&v).unwrap();
        assert_eq!(ws.name, "research");
        assert!(ws.default && ws.usable());
        let idle = Workspace::from_json(&serde_json::json!({"id": "w2", "name": "demo", "description": null, "default": false, "url": "https://x.smartloop.ai", "url_ready": false, "status": null})).unwrap();
        assert!(!idle.usable());
        assert_eq!(idle.description, "");
        assert!(idle.why_not().contains("t5m up -w demo"));
        assert_eq!(Workspace::from_json(&serde_json::json!({"name": "x"})), None);
    }

    #[test]
    fn reads_the_models_a_workspace_names() {
        let v = serde_json::json!({
            "id": "w1", "name": "big", "base_model": "qwen3.5-9b", "embedding_model": null,
        });
        let ws = Workspace::from_json(&v).unwrap();
        assert_eq!(ws.base_model.as_deref(), Some("qwen3.5-9b"));
        assert_eq!(ws.embedding_model, None);
        assert!(!ws.no_models());
        // Older replies without the fields: slp's defaults.
        let old = Workspace::from_json(&serde_json::json!({"id": "w2", "name": "a"})).unwrap();
        assert!(old.no_models());
    }

    /// A workspace that names its own models keeps them: nothing is sent.
    #[test]
    fn a_workspace_with_its_own_models_keeps_them() {
        let ws = Workspace::from_json(&serde_json::json!({
            "id": "w1", "name": "big", "embedding_model": "bge-m3-Q8_0.gguf",
        }))
        .unwrap();
        let kept = adopt_models(&Client::new(), &ws).unwrap();
        assert_eq!(kept, ws);
    }

    #[test]
    fn ours_are_the_builds_unless_the_environment_names_others() {
        let (base, embedding) = our_models();
        if std::env::var_os("SLP_API_BASE_MODEL_NAME").is_none() {
            assert_eq!(base.as_deref(), Some("sl-mini"));
        }
        if std::env::var_os("SLP_EMBEDDING_GGUF_FILE").is_none() {
            assert_eq!(embedding, "bge-m3-Q4_K_M.gguf");
        }
    }
}
