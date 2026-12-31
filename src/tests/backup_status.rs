//! What people see of the backups of the database ([`crate::server::backup_status`]).

use treat::extract::FromTreatRequest as _;

use super::fixture::ProjectFixture;
use super::paused_tokens::browser;
use super::restore::restored;
use super::{TestUser, execute, guard, user_with_token, valid};
use crate::AppState;
use crate::server::auth::Admin;
use crate::server::backup_status::{
    BackupStatus, KeyCopyForm, RestoreForm, backup_status, confirm_key_copy, confirm_restore,
};
use crate::server::overview::{Overview, overview};
use crate::server::storage::now_millis;

const HOUR: i64 = 60 * 60 * 1000;

pub(super) async fn status(state: &AppState, admin: &TestUser) -> BackupStatus {
    let browser = browser(state, admin).await;
    let admin = guard(&browser, state).await;
    backup_status(state, admin).await.unwrap()
}

/// `admin` says that they looked at the server after `restore`.
pub(super) async fn confirm(state: &AppState, admin: &TestUser, restore: &str) {
    let browser = browser(state, admin).await;
    let form = RestoreForm {
        restore: restore.into(),
    };
    let form = valid(form, state, &browser).await;
    let signed_in = guard(&browser, state).await;
    confirm_restore(state, signed_in, form).await.unwrap();
}

async fn start_page(state: &AppState, user: &TestUser) -> Overview {
    let browser = browser(state, user).await;
    let signed_in = guard(&browser, state).await;
    overview(state, signed_in).await.unwrap()
}

/// The state of a server that makes a backup each hour, and made and tested the last one so many hours ago.
async fn made(state: &AppState, made: i64, tested: i64) {
    let row = "INSERT INTO shelter_database_backups (number, name, made_at, bytes, tested_at) VALUES (?, ?, ?, 3, ?)";
    let (made, tested) = (now_millis() - made * HOUR, now_millis() - tested * HOUR);
    let number = 1 + made / HOUR;
    let values = [
        number.into(),
        number.to_string().into(),
        made.into(),
        tested.into(),
    ];
    execute(&state.db, row, values).await;
    let state_of_all =
        "INSERT INTO shelter_backup_state (one, minutes) VALUES (1, 60) ON CONFLICT DO NOTHING";
    execute(&state.db, state_of_all, []).await;
}

#[tokio::test]
async fn admins_hear_what_is_wrong_and_nobody_else() {
    let f = ProjectFixture::new("alice/tools").await;
    let admin = user_with_token(&f.state, "root", true).await;
    let empty = status(&f.state, &admin).await;
    assert!(empty.made_at.is_none() && empty.count == 0 && empty.minutes == 0);
    made(&f.state, 2, 47).await;
    let fine = status(&f.state, &admin).await;
    assert_eq!((fine.count, fine.bytes, fine.newest_bytes), (1, 3, 3));
    assert!(fine.problem.is_none() && fine.failure.is_none() && fine.tested_at.is_some());
    // Those of this server are on its own disk.
    assert!(fine.is_local && fine.store.ends_with("/assets"));
    assert_eq!(start_page(&f.state, &admin).await.backup_problem, None);

    // It fails, but not for long.
    let failing = "UPDATE shelter_backup_state SET failing_since = ?, error = 'the disk is full'";
    execute(&f.state.db, failing, [(now_millis() - HOUR).into()]).await;
    let failure = status(&f.state, &admin).await.failure.unwrap();
    assert_eq!(failure.why, "the disk is full");
    assert_eq!(start_page(&f.state, &admin).await.backup_problem, None);

    let later = "UPDATE shelter_database_backups SET made_at = made_at - ?";
    execute(&f.state.db, later, [HOUR.into()]).await;
    let late = status(&f.state, &admin).await;
    let problem = late.problem.unwrap();
    assert!(
        problem.starts_with("There is no new backup since"),
        "{problem}"
    );
    assert!(problem.ends_with(": the disk is full") && late.failure.is_none());
    let seen = start_page(&f.state, &admin).await.backup_problem;
    assert_eq!(seen, Some(problem));
    assert_eq!(start_page(&f.state, &f.alice).await.backup_problem, None);
    let alice = browser(&f.state, &f.alice).await;
    assert!(Admin::from_treat_request(&alice, &f.state).await.is_err());
}

#[tokio::test]
async fn the_question_for_a_copy_of_the_key_comes_with_each_key() {
    let f = ProjectFixture::new("alice/tools").await;
    let admin = user_with_token(&f.state, "root", true).await;
    let asked = status(&f.state, &admin).await;
    assert!(asked.key_copied_at.is_none());
    assert_eq!(asked.key, f.state.secrets.fingerprint());
    let answer = async |key: &str| {
        let browser = browser(&f.state, &admin).await;
        let form = valid(KeyCopyForm { key: key.into() }, &f.state, &browser).await;
        let signed_in = guard(&browser, &f.state).await;
        confirm_key_copy(&f.state, signed_in, form).await.unwrap();
        status(&f.state, &admin).await.key_copied_at
    };
    assert!(answer(&asked.key).await.is_some());
    // Someone put another key there, after another admin saw this one.
    assert!(answer("0123456789abcdef").await.is_none());
}

#[tokio::test]
async fn after_a_restore_people_see_what_to_do() {
    let f = ProjectFixture::new("alice/tools").await;
    let admin = user_with_token(&f.state, "root", true).await;
    assert!(status(&f.state, &admin).await.restored.is_none());
    let after = restored(&f).await;
    let seen = status(&after.state, &admin).await;
    let from = seen.restored.unwrap();
    assert!(from.number == 1 && from.is_reversible && from.made_at < from.restored_at);
    assert!(seen.problem.is_none());
    for (user, is_held) in [(&f.alice, false), (&admin, true)] {
        let page = start_page(&after.state, user).await;
        assert_eq!((page.paused, page.is_held), (1, is_held));
    }

    // It waits until someone has looked, however long that takes.
    let age = "UPDATE shelter_restored SET restored_at = restored_at - ?";
    execute(&after.state.db, age, [(40 * 24 * HOUR).into()]).await;
    let waiting = status(&after.state, &admin).await.restored.unwrap();
    confirm(&after.state, &admin, &waiting.held.unwrap().restore).await;
    assert!(status(&after.state, &admin).await.restored.is_none());
    assert!(!start_page(&after.state, &admin).await.is_held);
    execute(&after.state.db, age, [(-40 * 24 * HOUR).into()]).await;

    // A day later, the store deletes what only another backup needs. After a month, nobody has to look any more.
    for (days, is_shown) in [(1, true), (31, false)] {
        for earlier in [
            "UPDATE shelter_store_owner SET taken_at = taken_at - ?",
            "UPDATE shelter_restored SET restored_at = restored_at - ?",
        ] {
            execute(&after.state.db, earlier, [(days * 24 * HOUR).into()]).await;
        }
        let from = status(&after.state, &admin).await.restored;
        assert_eq!(
            from.map(|from| from.is_reversible),
            is_shown.then_some(false)
        );
    }
}
