//! The host lock against real OneDrive. Needs a signed-in account:
//!
//! ```sh
//! BALEYA_HOME=/path/with/account.json \
//!   cargo test -p baleya-core --test hostlock_live -- --ignored --nocapture
//! ```
//!
//! Makes a throwaway realm folder in the account's `Apps/Baleya`, and
//! deletes it afterwards.

use baleya_core::microsoft::account::Account;
use baleya_core::microsoft::onedrive::Drive;
use baleya_core::paths::Dirs;
use baleya_core::realm::hostlock::{self, Beat, Holder, Me, Take, Timing};
use baleya_core::realm::store::{OneDriveStore, SharedStore};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
#[ignore = "needs a signed-in Microsoft account"]
async fn one_host_at_a_time() {
    let dirs = Dirs::from_env().unwrap();
    let account = Account::load(&dirs)
        .unwrap()
        .expect("sign in first: baleya-cli account login");
    let drive = Drive::new(Arc::new(account));
    let app = drive.app_folder().await.unwrap().at().unwrap();
    let name = format!("lock-test-{}", std::process::id());
    let realm = drive.folder(&app, &name).await.unwrap().at().unwrap();
    let store: SharedStore = Arc::new(OneDriveStore::new(drive.clone(), realm.clone()));
    let profile = drive.account().profile().clone();
    let me = move |machine: &str| Me {
        account: profile.id.clone(),
        name: profile.name.clone(),
        machine: machine.to_string(),
    };
    let timing = Timing {
        beat_every: Duration::from_secs(2),
        stale_after: Duration::from_secs(20),
        max_delay: Duration::from_secs(5),
    };

    // Ten computers try to host at once: exactly one gets the lock.
    for round in 0..3 {
        let attempts = (0..10).map(|i| {
            let (store, me) = (store.clone(), me(&format!("machine-{round}-{i}")));
            tokio::spawn(async move { hostlock::take(&store, &me, timing).await })
        });
        let mut winners = Vec::new();
        for attempt in futures_util::future::join_all(attempts).await {
            if let Take::Taken(lock) = attempt.unwrap().unwrap() {
                winners.push(lock);
            }
        }
        println!("round {round}: {} winner(s)", winners.len());
        assert_eq!(winners.len(), 1, "round {round}");
        let lock = winners.remove(0);
        assert!(matches!(
            hostlock::holder(&store, timing).await.unwrap(),
            Holder::Host { lock: l, .. } if l.generation == lock.generation()
        ));
        lock.release().await.unwrap();
        assert!(matches!(
            hostlock::holder(&store, timing).await.unwrap(),
            Holder::Nobody { .. }
        ));
    }

    // A host that goes quiet loses the lock, and learns so on its next beat.
    let Take::Taken(sleepy) = hostlock::take(&store, &me("sleepy"), timing).await.unwrap() else {
        panic!("the realm should be free");
    };
    assert!(matches!(
        hostlock::take(&store, &me("eager"), timing).await.unwrap(),
        Take::Held { .. }
    ));
    // Its heartbeat stops, as when a laptop sleeps.
    let sleepy_lock = sleepy.shared();
    drop(sleepy);
    tokio::time::sleep(Duration::from_secs(25)).await;
    let Take::Taken(eager) = hostlock::take(&store, &me("eager"), timing).await.unwrap() else {
        panic!("a quiet host's lock should be free to take");
    };
    match sleepy_lock.check().await.unwrap() {
        Beat::Lost(by) => {
            println!(
                "the quiet host learned it lost the lock to {}",
                by.generation
            );
            assert_eq!(by.generation, eager.generation());
        }
        other => panic!("the quiet host should have lost the lock, not {other:?}"),
    }
    assert_eq!(eager.check().await.unwrap(), Beat::Held);
    eager.release().await.unwrap();

    drive.delete(&realm).await.unwrap();
}
