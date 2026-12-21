//! Signing in and out from the chat app: `/login`, by code or token, and
//! `/logout`, and keeping who's signed in up to date. Another docent, or
//! anything else using the same agent, can sign in or out too, so the
//! agent is asked again every `ACCOUNT_EVERY`.

use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use tokio::sync::mpsc::UnboundedSender;

use super::{App, AppEvent, Entry, Phase, refresh_models, send_usage};
use crate::api::auth;

/// How often the agent is asked who's signed in.
const ACCOUNT_EVERY: Duration = Duration::from_secs(10);

/// Who's signed in, as the welcome card, `/models` and `/status` show it,
/// and when the agent was last asked.
pub(super) struct SignIn {
    /// `None` until known, then the account or `None` for signed out.
    account: Option<Option<String>>,
    /// When the last ask came back; `None` while one is out, so a slow
    /// agent never has asks pile up.
    asked: Option<Instant>,
    /// Bumped whenever the account is set outright, by a sign-in or out
    /// here: an ask sent before that answers for the old account.
    generation: u64,
    /// A sign-in or out here is under way. Nothing is asked until it sets
    /// the account: the agent may already have the new one, and an answer
    /// read as a change from elsewhere would say so twice.
    changing: bool,
}

impl SignIn {
    pub(super) fn new() -> Self {
        SignIn { account: None, asked: Some(Instant::now()), generation: 0, changing: false }
    }

    /// `None` until known, then the account or `None` for signed out.
    pub(super) fn account(&self) -> &Option<Option<String>> {
        &self.account
    }

    /// Known to be signed out, not just not known yet.
    pub(super) fn signed_out(&self) -> bool {
        self.account == Some(None)
    }

    /// Set who's signed in, as a sign-in or out here reads it.
    pub(super) fn set(&mut self, account: Option<String>) {
        self.account = Some(account);
        self.generation += 1;
        self.changing = false;
    }

    /// A sign-in or out here starts: stop asking until it `set`s the
    /// account, and drop the answer to any ask already out.
    fn begin(&mut self) {
        self.generation += 1;
        self.changing = true;
    }

    /// Time to ask again: no sign-in or out here under way, none out, and
    /// the last came back long enough ago.
    fn due(&self) -> bool {
        !self.changing && self.asked.is_some_and(|at| at.elapsed() >= ACCOUNT_EVERY)
    }

    /// Take the answer to the ask sent at `generation`. True when it shows
    /// someone signed in or out since the account was last known, so what
    /// that changes needs reading again. An agent that can't say leaves
    /// the account as it was: not answering isn't signing out.
    fn checked(&mut self, generation: u64, result: Result<Option<String>, String>) -> bool {
        self.asked = Some(Instant::now());
        let Ok(account) = result else { return false };
        if generation != self.generation || self.account.as_ref() == Some(&account) {
            return false;
        }
        self.account.replace(account).is_some()
    }
}

impl App {
    /// Ask the agent who's signed in every `ACCOUNT_EVERY`, one ask at a
    /// time.
    pub(super) fn poll_account(&mut self) {
        if cfg!(test) || !matches!(self.phase, Phase::Ready) || !self.sign_in.due() {
            return;
        }
        self.sign_in.asked = None;
        let generation = self.sign_in.generation;
        self.spawn(move |client, tx| {
            let _ = tx.send(AppEvent::AccountChecked(generation, auth::status(&client)));
        });
    }

    /// Take the agent's answer to `poll_account`. Signed in or out
    /// elsewhere, it says so, and the models and usage are read again as
    /// they are after a sign-in here. Where it happened isn't known: another
    /// docent, the app, or the agent dropping an expired token.
    pub(super) fn account_checked(&mut self, generation: u64, result: Result<Option<String>, String>) {
        if !self.sign_in.checked(generation, result) {
            return;
        }
        self.entries.push(Entry::Notice(match self.sign_in.account() {
            Some(Some(who)) => format!("Logged in as {}", who),
            _ => "Logged out · /login to sign in again".to_string(),
        }));
        if cfg!(test) {
            return;
        }
        let project = self.project.clone();
        self.spawn(move |client, tx| {
            refresh_models(&client, &tx, project);
            send_usage(&client, &tx);
        });
    }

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
        self.sign_in.begin();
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
        self.sign_in.begin();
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
        self.sign_in.begin();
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

    use super::SignIn;
    use crate::tui::tests::{app, screen};
    use crate::tui::{AppEvent, Entry, Phase};

    /// A sign-in state whose account is already known as `account`.
    fn known(account: Option<&str>) -> SignIn {
        let mut sign_in = SignIn::new();
        sign_in.set(account.map(String::from));
        sign_in
    }

    #[test]
    fn the_first_answer_sets_the_account_without_a_refresh() {
        let mut sign_in = SignIn::new();
        assert!(!sign_in.checked(0, Ok(Some("me".into()))));
        assert_eq!(sign_in.account(), &Some(Some("me".to_string())));
    }

    #[test]
    fn signing_in_or_out_elsewhere_is_picked_up_and_refreshes() {
        let mut sign_in = known(None);
        let generation = sign_in.generation;
        assert!(sign_in.checked(generation, Ok(Some("me".into()))));
        assert_eq!(sign_in.account(), &Some(Some("me".to_string())));
        assert!(sign_in.checked(generation, Ok(None)));
        assert!(sign_in.signed_out());
        // No change, nothing to read again.
        assert!(!sign_in.checked(generation, Ok(None)));
    }

    #[test]
    fn an_agent_that_cant_say_doesnt_sign_out() {
        let mut sign_in = known(Some("me"));
        let generation = sign_in.generation;
        assert!(!sign_in.checked(generation, Err("Failed to read sign-in status".into())));
        assert_eq!(sign_in.account(), &Some(Some("me".to_string())));
    }

    #[test]
    fn an_answer_from_before_a_sign_out_here_is_dropped() {
        let mut sign_in = known(Some("me"));
        let asked_at = sign_in.generation;
        sign_in.set(None);
        assert!(!sign_in.checked(asked_at, Ok(Some("me".into()))));
        assert!(sign_in.signed_out());
    }

    #[test]
    fn a_sign_in_here_isnt_also_read_as_one_elsewhere() {
        let mut sign_in = known(None);
        sign_in.asked = Some(std::time::Instant::now() - super::ACCOUNT_EVERY);
        let asked_at = sign_in.generation;
        sign_in.begin();
        assert!(!sign_in.due(), "no asks while it's under way");
        // The agent has the token before this sign-in sets the account.
        assert!(!sign_in.checked(asked_at, Ok(Some("me".into()))));
        assert!(sign_in.signed_out());
        sign_in.set(Some("me".into()));
        sign_in.asked = Some(std::time::Instant::now() - super::ACCOUNT_EVERY);
        assert!(sign_in.due(), "asking again once it's done");
        assert!(!sign_in.checked(sign_in.generation, Ok(Some("me".into()))));
    }

    #[test]
    fn one_ask_at_a_time() {
        let mut sign_in = SignIn::new();
        assert!(!sign_in.due(), "just started: the first read is load_account's");
        sign_in.asked = None;
        assert!(!sign_in.due(), "one is out");
        sign_in.asked = Some(std::time::Instant::now() - super::ACCOUNT_EVERY);
        assert!(sign_in.due());
        sign_in.checked(0, Ok(None));
        assert!(!sign_in.due(), "just answered");
    }

    #[test]
    fn the_card_follows_a_sign_in_elsewhere() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.project = Some(("p1".into(), "Default".into()));
        app.apply(AppEvent::Account(None));
        let generation = app.sign_in.generation;
        app.apply(AppEvent::AccountChecked(generation, Ok(Some("you@example.com".into()))));
        assert!(screen(&app, 100, 30).contains("you@example.com"));
    }

    /// The notices `app` has shown, in order.
    fn notices(app: &crate::tui::App) -> Vec<String> {
        app.entries
            .iter()
            .filter_map(|e| match e {
                Entry::Notice(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn signing_in_or_out_elsewhere_says_so() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.apply(AppEvent::Account(None));
        let generation = app.sign_in.generation;
        app.apply(AppEvent::AccountChecked(generation, Ok(Some("Ann <ann@example.com>".into()))));
        app.apply(AppEvent::AccountChecked(generation, Ok(Some("Ann <ann@example.com>".into()))));
        app.apply(AppEvent::AccountChecked(generation, Ok(None)));
        assert_eq!(
            notices(&app),
            vec!["Logged in as Ann <ann@example.com>".to_string(), "Logged out · /login to sign in again".to_string()]
        );
    }

    #[test]
    fn the_first_answer_and_an_agent_that_cant_say_stay_quiet() {
        let mut app = app();
        app.phase = Phase::Ready;
        app.apply(AppEvent::AccountChecked(0, Ok(Some("me".into()))));
        app.apply(AppEvent::AccountChecked(0, Err("Failed to read sign-in status".into())));
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    }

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
