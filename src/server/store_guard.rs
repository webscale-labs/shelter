//! Watches over the store of a server that runs.
//!
//! Every minute, it looks whose the store is ([`store_id`](crate::server::store_id)). If someone restored a backup
//! elsewhere, that is another server, and this one ends: what people push to it is lost. Else the files go that nothing
//! needs any more, every 10 minutes: only right after this look ([`Storage::clean_up`]), and not on the day after a
//! restore or an `adopt-store`, as someone may find that it was the wrong backup or database.

use std::sync::Arc;
use std::time::Duration;

use treat::assets::sqlx;

use crate::server::background::Background;
use crate::server::storage::{Storage, now_millis};
use crate::server::store_id::{TakeOver, TakenOver};

const LOOKS: Duration = Duration::from_secs(60);
const CLEANS: Duration = Duration::from_secs(10 * 60);

pub(crate) fn spawn(storage: Arc<Storage>, background: &Background) {
    let of_both = || (storage.clone(), background.clone());
    // It goes on while the other one deletes, which can take long, and ends that.
    let (storage, stop) = of_both();
    background.every(LOOKS, move || {
        let (storage, stop) = (storage.clone(), stop.clone());
        async move {
            is_own(&storage, &stop).await;
        }
    });
    let (storage, stop) = of_both();
    background.every(CLEANS, move || {
        let (storage, stop) = (storage.clone(), stop.clone());
        async move { pass(&storage, &stop, now_millis()).await }
    });
}

/// Whether the store is that of this server, which goes on. If it is that of another one, this one ends.
async fn is_own(storage: &Storage, background: &Background) -> bool {
    let error = match background.until_stop(storage.check_owner()).await {
        Some(Ok(())) => return true,
        Some(Err(error)) => error,
        None => return false,
    };
    if error.is::<TakenOver>() {
        background.fail(error.to_string());
    } else {
        tracing::warn!("nothing is deleted from the store for now: {error:#}");
    }
    false
}

/// Looks, and then deletes what nothing needs at the time `now`.
pub(crate) async fn pass(storage: &Storage, background: &Background, now: i64) {
    if !is_own(storage, background).await {
        return;
    }
    let cleaned = async {
        if !TakeOver::read(storage.pool()).await?.is_recent(now) {
            storage.clean_up(background).await?;
        }
        // Nobody can confirm these any more.
        let mut tx = storage.write_tx().await?;
        sqlx::query("DELETE FROM shelter_paused_tokens WHERE expires_at <= ?")
            .bind(now / 1000)
            .execute(&mut *tx)
            .await?;
        anyhow::Ok(tx.commit().await?)
    };
    if let Err(error) = cleaned.await {
        tracing::warn!("could not delete what nobody needs from the store: {error:#}");
    }
}
