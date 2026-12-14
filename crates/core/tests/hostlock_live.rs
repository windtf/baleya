//! The host lock against real OneDrive. Needs a signed-in account:
//!
//! ```sh
//! BALEYA_HOME=/path/with/account.json \
//!   cargo test -p baleya-core --test hostlock_live -- --ignored --nocapture
//! ```
//!
//! Makes a throwaway realm folder in the account's `Apps/Baleya`, and
//! deletes it afterwards.

use baleya_core::account::Account;
use baleya_core::hostlock::{self, Beat, Holder, Take, Timing};
use baleya_core::onedrive::Drive;
use baleya_core::paths::Dirs;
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
    let timing = Timing {
        beat_every: Duration::from_secs(2),
        stale_after: Duration::from_secs(20),
    };

    // Ten computers try to host at once: exactly one gets the lock.
    for round in 0..3 {
        let attempts = (0..10).map(|i| {
            let (drive, realm) = (drive.clone(), realm.clone());
            tokio::spawn(async move {
                hostlock::take(&drive, &realm, &format!("machine-{round}-{i}"), timing).await
            })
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
            hostlock::holder(&drive, &realm, timing).await.unwrap(),
            Holder::Host { lock: l, .. } if l.generation == lock.generation()
        ));
        lock.release().await.unwrap();
        assert!(matches!(
            hostlock::holder(&drive, &realm, timing).await.unwrap(),
            Holder::Nobody { .. }
        ));
    }

    // A host that goes quiet loses the lock, and learns so on its next beat.
    let Take::Taken(sleepy) = hostlock::take(&drive, &realm, "sleepy", timing)
        .await
        .unwrap()
    else {
        panic!("the realm should be free");
    };
    assert!(matches!(
        hostlock::take(&drive, &realm, "eager", timing)
            .await
            .unwrap(),
        Take::Held { .. }
    ));
    tokio::time::sleep(Duration::from_secs(25)).await;
    let Take::Taken(eager) = hostlock::take(&drive, &realm, "eager", timing)
        .await
        .unwrap()
    else {
        panic!("a quiet host's lock should be free to take");
    };
    match sleepy.beat().await.unwrap() {
        Beat::Lost(by) => {
            println!(
                "the quiet host learned it lost the lock to {}",
                by.generation
            );
            assert_eq!(by.generation, eager.generation());
        }
        Beat::Held => panic!("the quiet host should have lost the lock"),
    }
    assert_eq!(eager.beat().await.unwrap(), Beat::Held);
    eager.release().await.unwrap();

    drive.delete(&realm).await.unwrap();
}
