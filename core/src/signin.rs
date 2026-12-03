//! Warning when Frame.io or Portal signs this machine out, or Portal is about to.
//!
//! A lost sign-in stops work without failing anything: nothing is queued, so
//! nothing turns red. [`alerts`](App::signin_alerts) says which sign-ins are
//! missing; the window's banner and the menu bar icon show it for as long as it
//! is true, and [`spawn`] posts one notification when it becomes true.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::app::App;

/// How often the sign-ins are looked at. No network: both are cached.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// How often Frame.io is asked whether the session still works. An idle app
/// makes no call of its own, so it would not notice until the next transfer.
const ASK_EVERY: Duration = Duration::from_secs(10 * 60);

/// How long before Portal's session ends the warning starts.
const SOON_SECS: i64 = 24 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Alert {
    Frameio,
    Portal,
    /// Portal's session, which using it doesn't extend, has under a day left.
    PortalSoon,
}

impl Alert {
    pub fn title(self) -> &'static str {
        match self {
            Alert::Frameio => "Signed out of Frame.io",
            Alert::Portal => "Signed out of Portal",
            Alert::PortalSoon => "Portal sign-in ends within a day",
        }
    }

    /// Whether this one is fixed at Portal's sign-in, in Settings.
    pub fn is_portal(self) -> bool {
        self != Alert::Frameio
    }

    /// What has stopped, or will.
    pub fn consequence(self) -> &'static str {
        match self {
            Alert::Frameio => "Uploads and watch folders are stopped until you sign in.",
            Alert::Portal => "New or changed projects won't sync until you sign in.",
            Alert::PortalSoon => "Sign in again now so projects keep syncing.",
        }
    }
}

impl App {
    /// The sign-ins that are needed and missing.
    ///
    /// Frame.io: the session was refused, or there is none and a watch folder
    /// is on. A machine that was never set up is not warned. Portal: it is
    /// switched on and the last check found no sign-in it would accept. A
    /// Portal that can't be reached is not a sign-out.
    pub fn signin_alerts(&self) -> Vec<Alert> {
        let mut out = Vec::new();
        if !self.auth.logged_in() && (self.auth.expired() || self.watching()) {
            out.push(Alert::Frameio);
        }
        let s = self.settings();
        if s.portal_enabled && !s.portal_url.trim().is_empty() {
            let left = self.portal_expires.load(Ordering::Relaxed) - crate::xfer::now_ms() / 1000;
            if self.portal_signed_out.load(Ordering::Relaxed) {
                out.push(Alert::Portal);
            } else if (1..=SOON_SECS).contains(&left) {
                out.push(Alert::PortalSoon);
            }
        }
        out
    }

    fn watching(&self) -> bool {
        self.hist().map(|h| h.watches().unwrap_or_default().iter().any(|w| w.enabled)).unwrap_or(false)
    }
}

/// The services in `now` that weren't in `before`: the ones to notify about.
fn newly(before: &BTreeSet<Alert>, now: &BTreeSet<Alert>) -> Vec<Alert> {
    now.difference(before).copied().collect()
}

/// Watches both sign-ins for as long as the app runs.
pub fn spawn(app: Arc<App>) {
    let ask = Arc::clone(&app);
    tokio::spawn(async move {
        loop {
            if ask.auth.logged_in() {
                // No timeout here: dropping this while it refreshes could lose
                // the new token Adobe just issued.
                let _ = ask.api.me(&CancellationToken::new()).await;
            }
            tokio::time::sleep(ASK_EVERY).await;
        }
    });
    tokio::spawn(async move {
        let mut before = BTreeSet::new();
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            let now: BTreeSet<Alert> = app.signin_alerts().into_iter().collect();
            if now == before {
                continue;
            }
            for s in newly(&before, &now) {
                if let Some(h) = app.hist() {
                    h.log(&format!("SIGNIN   {}. {}", s.title(), s.consequence()));
                }
                crate::notify::notify(s.title(), s.consequence(), Some("Basso"));
            }
            before = now;
            app.signin_changed();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_sign_out_is_notified_once_and_again_after_a_sign_in() {
        let none = BTreeSet::new();
        let portal = BTreeSet::from([Alert::Portal]);
        let both = BTreeSet::from([Alert::Frameio, Alert::Portal]);
        assert_eq!(newly(&none, &portal), vec![Alert::Portal]);
        assert!(newly(&portal, &portal).is_empty(), "still signed out: said already");
        assert_eq!(newly(&portal, &both), vec![Alert::Frameio], "only the new one");
        assert!(newly(&both, &none).is_empty(), "signing in is not a warning");
        assert_eq!(newly(&none, &portal), vec![Alert::Portal], "lost again: said again");
    }
}
