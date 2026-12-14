#![cfg(test)]

use crate::*;
use game_application::{
    ApplicationError, OutboxItem, OutboxPublisher, OutboxRepository, RequestId, UserId,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::oneshot,
};

fn event() -> CommittedEvent {
    CommittedEvent {
        clock: game_application::ClockState::start(
            game_application::TimeControl::for_pool(game_application::rating::Pool::TenMinute30),
            game_application::Timestamp::new(0).unwrap(),
        )
        .unwrap(),
        evaluated_at: game_application::Timestamp::new(0).unwrap(),
        game_id: GameId::new("棋.*\0").unwrap(),
        origin: game_application::EventOrigin::User {
            request_id: RequestId::new("move-0").unwrap(),
            user_id: UserId::new("black").unwrap(),
        },
        seq: 1,
        event: DomainEvent::MoveCommitted {
            movement: "7g7f".parse().unwrap(),
            in_check: false,
            legal_moves: Some(vec!["3c3d".parse().unwrap()]),
            result: None,
        },
    }
}
struct Queue(Arc<AtomicBool>);
#[async_trait]
impl OutboxRepository for Queue {
    type Cursor = ();
    async fn next_pending(&mut self) -> Result<Option<OutboxItem<()>>, ApplicationError> {
        Ok(Some(OutboxItem {
            cursor: (),
            event: event(),
        }))
    }
    async fn mark_published(&mut self, _: &OutboxItem<()>) -> Result<(), ApplicationError> {
        self.0.store(true, Ordering::SeqCst);
        Ok(())
    }
}
async fn command(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Vec<Vec<u8>> {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let count: usize = line.trim().strip_prefix('*').unwrap().parse().unwrap();
    let mut args = Vec::new();
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        let length: usize = line.trim().strip_prefix('$').unwrap().parse().unwrap();
        let mut bytes = vec![0; length + 2];
        reader.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes[length..], b"\r\n");
        bytes.truncate(length);
        args.push(bytes);
    }
    args
}
async fn server(
    reply: &'static [u8],
) -> (
    String,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let (seen_tx, seen_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (read, mut write) = socket.into_split();
        let mut reader = BufReader::new(read);
        loop {
            let args = command(&mut reader).await;
            match args[0].as_slice() {
                b"CLIENT" => write.write_all(b"+OK\r\n").await.unwrap(),
                b"PUBLISH" => {
                    assert_eq!(args.len(), 3);
                    assert_eq!(args[1], game_channel(&event().game_id).as_bytes());
                    assert_eq!(args[2], encode(&event()).unwrap());
                    break;
                }
                other => panic!("unexpected Valkey command {other:?}"),
            }
        }
        seen_tx.send(()).unwrap();
        release_rx.await.unwrap();
        if !reply.is_empty() {
            let _ = write.write_all(reply).await;
            let mut extra = Vec::new();
            reader.read_to_end(&mut extra).await.unwrap();
            assert!(
                extra.is_empty(),
                "failed publication must not send another command"
            );
        } else {
            drop(write);
            drop(reader);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "transport must not reconnect"
        );
    });
    (url, seen_rx, release_tx, task)
}

#[tokio::test]
async fn outbox_marks_only_after_a_valid_publish_response_including_no_subscribers() {
    for (reply, accepted) in [
        (b":0\r\n".as_slice(), true),
        (b":3\r\n".as_slice(), true),
        (b"-NOPERM publish denied\r\n".as_slice(), false),
        (b"+OK\r\n".as_slice(), false),
        (b"$1\r\n0\r\n".as_slice(), false),
        (b":-1\r\n".as_slice(), false),
        (b"".as_slice(), false),
    ] {
        let (url, seen, release, server) = server(reply).await;
        let transport = ValkeyEventPublisher::connect(&url).await.unwrap();
        let marked = Arc::new(AtomicBool::new(false));
        let queue = Queue(marked.clone());
        let mut job =
            tokio::spawn(
                async move { OutboxPublisher::new(queue, transport).publish_next().await },
            );
        seen.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut job)
                .await
                .is_err()
        );
        assert!(!marked.load(Ordering::SeqCst));
        release.send(()).unwrap();
        assert_eq!(job.await.unwrap().is_ok(), accepted);
        assert_eq!(marked.load(Ordering::SeqCst), accepted);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn cancelled_publication_cannot_reuse_a_connection_or_reconnect() {
    let (url, seen, release, server) = server(b":0\r\n").await;
    let mut publisher = ValkeyEventPublisher::connect(&url).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), publisher.publish(&event()))
            .await
            .is_err()
    );
    seen.await.unwrap();
    assert!(publisher.publish(&event()).await.is_err());
    release.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn publication_timeout_leaves_the_outbox_pending() {
    let (url, seen, release, server) = server(b":0\r\n").await;
    let transport = ValkeyEventPublisher::connect(&url).await.unwrap();
    let marked = Arc::new(AtomicBool::new(false));
    let queue = Queue(marked.clone());
    let job =
        tokio::spawn(async move { OutboxPublisher::new(queue, transport).publish_next().await });
    seen.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(6), job)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(!marked.load(Ordering::SeqCst));
    release.send(()).unwrap();
    server.await.unwrap();
}
