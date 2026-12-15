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
use baleya_core::realm::hostlock::{self, Holder, Me, Timing};
use baleya_core::realm::store::{OneDriveStore, SharedStore};
use baleya_core::realm::testing::{self, LockDriver};
use baleya_lock::Outcome;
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
    // Fails the test if OneDrive serves a stale read, or a lock is taken
    // twice.
    let store: SharedStore =
        testing::Watched::around(Arc::new(OneDriveStore::new(drive.clone(), realm.clone())));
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
            tokio::spawn(async move {
                let mut host = LockDriver::new(&store, &me, timing);
                let took = host.host().await;
                (host, took)
            })
        });
        let mut winners = Vec::new();
        for attempt in futures_util::future::join_all(attempts).await {
            match attempt.unwrap() {
                (host, Ok(_)) => winners.push(host),
                (_, Err(outcome)) => assert_eq!(outcome, Outcome::Held, "round {round}"),
            }
        }
        println!("round {round}: {} winner(s)", winners.len());
        assert_eq!(winners.len(), 1, "round {round}");
        let mut lock = winners.remove(0);
        assert!(matches!(
            hostlock::holder(&store, timing).await.unwrap(),
            Holder::Host { lock: l, .. } if l.generation == lock.generation()
        ));
        assert_eq!(lock.stop().await, Outcome::Done);
        assert!(matches!(
            hostlock::holder(&store, timing).await.unwrap(),
            Holder::Nobody { .. }
        ));
    }

    // A host that goes quiet loses the lock, and learns so when it wakes.
    let mut sleepy = LockDriver::new(&store, &me("sleepy"), timing);
    sleepy.host().await.expect("the realm should be free");
    assert_eq!(
        LockDriver::new(&store, &me("eager"), timing).host().await,
        Err(Outcome::Held)
    );
    // Its heartbeat stops, as when a laptop sleeps: nothing runs it.
    tokio::time::sleep(Duration::from_secs(25)).await;
    let mut eager = LockDriver::new(&store, &me("eager"), timing);
    let taken = eager
        .host()
        .await
        .expect("a quiet host's lock should be free to take");
    assert_eq!(sleepy.ended().await, Outcome::SetAside);
    println!("the quiet host learned it lost the lock to {taken}");
    assert!(matches!(
        hostlock::holder(&store, timing).await.unwrap(),
        Holder::Host { lock: l, .. } if l.generation == taken
    ));
    assert_eq!(eager.stop().await, Outcome::Done);

    drive.delete(&realm).await.unwrap();
}
