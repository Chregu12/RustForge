use rf_mail::{
    manager::MailManager, Address, FileMailer, Mail, MailBuilder, MailError, Mailer, TransportPool,
};
use std::{path::Path, sync::Arc, time::Duration};

fn mail(subject: &str) -> Mail {
    MailBuilder::new()
        .from(Address::new("sender@example.test"))
        .to("recipient@example.test")
        .subject(subject)
        .text("Local fixture")
        .build()
        .unwrap()
}

fn subjects(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .map(|body| {
            body.lines()
                .find_map(|line| line.strip_prefix("Subject: "))
                .unwrap()
                .to_owned()
        })
        .collect();
    names.sort();
    names
}

#[tokio::test(start_paused = true)]
async fn failover_uses_a_durable_backup_and_restores_the_primary_after_cooldown() {
    let folder = tempfile::tempdir().unwrap();
    let primary = folder.path().join("primary");
    let backup = folder.path().join("backup");
    std::fs::write(&primary, "block directory creation").unwrap();
    let manager = MailManager::failover(
        vec![
            MailManager::new(FileMailer::new(&primary)),
            MailManager::new(FileMailer::new(&backup)),
        ],
        Duration::from_secs(5),
    )
    .unwrap();
    manager.send(mail("initial outage")).await.unwrap();
    std::fs::remove_file(&primary).unwrap();
    manager.send(mail("cooldown")).await.unwrap();
    assert!(!primary.exists());
    tokio::time::advance(Duration::from_secs(6)).await;
    manager.send(mail("primary recovered")).await.unwrap();
    assert_eq!(subjects(&primary), ["primary recovered"]);
    assert_eq!(subjects(&backup), ["cooldown", "initial outage"]);
}

#[tokio::test]
async fn cloned_round_robin_uses_the_same_cursor_and_preserves_the_suppression_boundary() {
    let folder = tempfile::tempdir().unwrap();
    let first = folder.path().join("first");
    let second = folder.path().join("second");
    let pool = TransportPool::round_robin(
        vec![
            Arc::new(FileMailer::new(&first)),
            Arc::new(FileMailer::new(&second)),
        ],
        Duration::from_secs(10),
    )
    .unwrap();
    pool.send(mail("first delivery")).await.unwrap();
    pool.clone().send(mail("second delivery")).await.unwrap();
    pool.send(mail("third delivery")).await.unwrap();
    assert_eq!(subjects(&first), ["first delivery", "third delivery"]);
    assert_eq!(subjects(&second), ["second delivery"]);

    struct Suppressed;
    #[async_trait::async_trait]
    impl Mailer for Suppressed {
        async fn send(&self, _mail: Mail) -> Result<(), MailError> {
            Err(MailError::RecipientsSuppressed)
        }
    }
    let pool = TransportPool::failover(
        vec![Arc::new(Suppressed), Arc::new(FileMailer::new(&first))],
        Duration::ZERO,
    )
    .unwrap();
    assert!(matches!(
        pool.send(mail("suppressed message")).await,
        Err(MailError::RecipientsSuppressed)
    ));
    assert_eq!(subjects(&first), ["first delivery", "third delivery"]);
}
