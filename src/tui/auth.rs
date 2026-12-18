//! Signing in and out from the chat app: `/login`, by code or token, and
//! `/logout`, and reading who's signed in for the welcome card.

use reqwest::blocking::Client;
use tokio::sync::mpsc::UnboundedSender;

use super::{App, AppEvent, refresh_models, send_usage};
use crate::api::auth;

impl App {
    /// Read who's signed in, for the welcome card.
    pub(super) fn load_account(&self) {
        if cfg!(test) {
            return;
        }
        self.spawn(|client, tx| {
            let _ = tx.send(AppEvent::Account(auth::account(&client)));
        });
    }

    /// Sign in with `token`, then refresh what a sign-in changes.
    pub(super) fn login(&mut self, token: String) {
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            let _ = tx.send(match auth::login(&client, &token) {
                Ok(who) => AppEvent::Notice(who),
                Err(e) => AppEvent::Error(e),
            });
            signed_in_or_out(&client, &tx, project);
        });
    }

    /// Sign in with a code entered on any device's browser, then refresh as
    /// a token sign-in does.
    pub(super) fn device_login(&mut self) {
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            let notify = tx.clone();
            let result = auth::device_login(&client, |code, url| {
                let _ = notify.send(AppEvent::Notice(format!("To sign in, open {} and confirm the code {}", url, code)));
            });
            let _ = tx.send(match result {
                Ok(who) => AppEvent::Notice(who),
                Err(e) => AppEvent::Error(e),
            });
            signed_in_or_out(&client, &tx, project);
        });
    }

    /// Sign out, then refresh as a sign-in does.
    pub(super) fn logout(&mut self) {
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            let _ = tx.send(match auth::logout(&client) {
                Ok(()) => AppEvent::Notice("Logged out".to_string()),
                Err(e) => AppEvent::Error(e),
            });
            signed_in_or_out(&client, &tx, project);
        });
    }
}

/// Re-read what signing in or out changes: the models a sign-in unlocks,
/// the account's usage, and who's signed in now.
fn signed_in_or_out(client: &Client, tx: &UnboundedSender<AppEvent>, project: Option<(String, String)>) {
    refresh_models(client, tx, project);
    send_usage(client, tx);
    let _ = tx.send(AppEvent::Account(auth::account(client)));
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use crate::tui::Phase;
    use crate::tui::tests::{app, screen};

    #[test]
    fn login_masks_the_token_and_keeps_it_out_of_history() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.input = "/login --token".into();
        app.submit();
        assert!(app.token_entry);
        app.input = "sl_secret".into();
        app.cursor = 9;
        let text = screen(&app, 80, 24);
        assert!(text.contains("token: •••••••••"), "{}", text);
        assert!(!text.contains("sl_secret"), "{}", text);
        assert!(text.contains("[enter] sign in  [esc] cancel"), "{}", text);
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.token_entry && app.input.is_empty());
        assert_eq!(app.history, vec!["/login".to_string()]);
    }
}
