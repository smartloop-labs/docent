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
        })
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
}
