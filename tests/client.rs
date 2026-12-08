mod common;
use common::*;
use mattermost_mcp::{client::Backoff, state};
use std::{sync::atomic::Ordering, time::Duration};

#[tokio::test]
async fn ping_interval_any_frame_and_disabled() {
    let mm = Fake::new().await;
    let dir = tempdir();
    mm.state.arbitrary_answer.store(true, Ordering::SeqCst);
    let _run = mm.start(mm.config(dir.path(), 40)).await;
    wait(|| mm.state.pings.load(Ordering::SeqCst) >= 4).await;
    assert_eq!(mm.state.connections.load(Ordering::SeqCst), 1);
    let frames = mm.state.frames.lock().unwrap().clone();
    assert_eq!(frames[0]["action"], "authentication_challenge");
    assert_eq!(frames[0]["data"]["token"], "token-placeholder");
    for pair in frames.windows(2) {
        assert!(pair[0]["seq"].as_u64() < pair[1]["seq"].as_u64());
    }
    drop(_run);
    let mm = Fake::new().await;
    let _run = mm.start(mm.config(dir.path(), 0)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(mm.state.pings.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn unanswered_ping_reconnects_once_and_backfills_again() {
    let mm = Fake::new().await;
    let dir = tempdir();
    mm.state.answer.store(false, Ordering::SeqCst);
    let _run = mm.start(mm.config(dir.path(), 40)).await;
    wait(|| mm.state.connections.load(Ordering::SeqCst) >= 2).await;
    mm.state.answer.store(true, Ordering::SeqCst);
    wait(|| mm.state.backfills.load(Ordering::SeqCst) >= 2).await;
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert_eq!(mm.state.connections.load(Ordering::SeqCst), 2);
    assert_eq!(mm.state.max_active.load(Ordering::SeqCst), 1);
    let frames = mm.state.frames.lock().unwrap();
    for pair in frames.windows(2) {
        assert!(pair[0]["seq"].as_u64() < pair[1]["seq"].as_u64());
    }
}
#[tokio::test]
async fn close_and_ping_timeout_share_one_loss_path() {
    let mm = Fake::new().await;
    let dir = tempdir();
    mm.state.answer.store(false, Ordering::SeqCst);
    let _run = mm.start(mm.config(dir.path(), 60)).await;
    wait(|| mm.state.pings.load(Ordering::SeqCst) > 0).await;
    mm.close();
    mm.state.answer.store(true, Ordering::SeqCst);
    wait(|| mm.state.connections.load(Ordering::SeqCst) == 2).await;
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(mm.state.connections.load(Ordering::SeqCst), 2);
    assert_eq!(mm.state.max_active.load(Ordering::SeqCst), 1);
}
#[test]
fn exponential_backoff_caps_and_resets() {
    let mut b = Backoff::default();
    assert_eq!(
        (0..8).map(|_| b.next_delay().as_secs()).collect::<Vec<_>>(),
        [1, 2, 4, 8, 16, 30, 30, 30]
    );
    b.reset();
    assert_eq!(b.next_delay(), Duration::from_secs(1));
}
#[tokio::test]
async fn backfill_oldest_first_names_bot_filter_and_position() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let config = mm.config(dir.path(), 0);
    state::save(&config.state_file(), &post("p0", 100)).unwrap();
    let mut bot = post("own", 250);
    bot.user_id = "bot-placeholder".into();
    *mm.state.posts.lock().unwrap() = vec![post("p0", 100), post("p1", 200), bot, post("p2", 300)];
    let mut run = mm.start(config.clone()).await;
    let one = run.receive().await;
    assert_eq!(one.post.id, "p1");
    assert_eq!(one.sender_name, "alice");
    assert_eq!(run.receive().await.post.id, "p2");
    run.quiet().await;
    assert_eq!(state::load(&config.state_file()).unwrap().post_id, "p2");
}
#[tokio::test]
async fn first_connect_records_without_replay_and_corrupt_state_recovers() {
    for corrupt in [false, true] {
        let mm = Fake::new().await;
        let dir = tempdir();
        let config = mm.config(dir.path(), 0);
        if corrupt {
            std::fs::write(config.state_file(), "broken").unwrap();
        }
        *mm.state.posts.lock().unwrap() = vec![post("p0", 100), post("p1", 200)];
        let mut run = mm.start(config.clone()).await;
        wait(|| state::load(&config.state_file()).is_some()).await;
        assert_eq!(state::load(&config.state_file()).unwrap().post_id, "p1");
        run.quiet().await;
    }
}
#[tokio::test]
async fn live_hold_preserves_order_and_deduplicates_backfill_overlap() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let config = mm.config(dir.path(), 0);
    state::save(&config.state_file(), &post("p0", 100)).unwrap();
    *mm.state.posts.lock().unwrap() = vec![post("p1", 200), post("p2", 300)];
    mm.state.hold.store(true, Ordering::SeqCst);
    let mut run = mm.start(config).await;
    wait(|| mm.state.backfills.load(Ordering::SeqCst) == 1).await;
    mm.send(&post("p2", 300));
    mm.send(&post("p3", 400));
    run.quiet().await;
    mm.state.gate.add_permits(1);
    for id in ["p1", "p2", "p3"] {
        assert_eq!(run.receive().await.post.id, id);
    }
    mm.send(&post("p3", 400));
    run.quiet().await;
}
#[tokio::test]
async fn live_position_never_moves_backwards_and_echo_is_filtered() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let config = mm.config(dir.path(), 0);
    state::save(&config.state_file(), &post("p0", 100)).unwrap();
    let mut run = mm.start(config.clone()).await;
    mm.send(&post("p9", 900));
    assert_eq!(run.receive().await.post.id, "p9");
    mm.send(&post("older", 500));
    assert_eq!(run.receive().await.post.id, "older");
    let mut bot = post("own", 1000);
    bot.user_id = "bot-placeholder".into();
    mm.send(&bot);
    run.quiet().await;
    assert_eq!(state::load(&config.state_file()).unwrap().post_id, "p9");
}
#[tokio::test]
async fn reconnect_backfills_posts_missed_after_disconnect() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let config = mm.config(dir.path(), 0);
    state::save(&config.state_file(), &post("p0", 100)).unwrap();
    let mut run = mm.start(config).await;
    run.quiet().await;
    mm.close();
    *mm.state.posts.lock().unwrap() = vec![post("missed", 200)];
    assert_eq!(run.receive().await.post.id, "missed");
}
#[tokio::test]
async fn failed_backfill_flushes_live_and_username_failure_is_best_effort() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let config = mm.config(dir.path(), 0);
    *mm.state.fail.lock().unwrap() = Some("/posts".into());
    let mut run = mm.start(config).await;
    mm.send(&post("live", 100));
    assert_eq!(run.receive().await.post.id, "live");
    *mm.state.fail.lock().unwrap() = Some("/users/ids".into());
    let client = mattermost_mcp::client::Client::new(mm.config(dir.path(), 0)).unwrap();
    assert!(client.usernames(&[post("p", 1)]).await.is_empty());
}
#[tokio::test]
async fn failed_connections_back_off_and_success_resets_real_retry_delay() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let client = mattermost_mcp::client::Client::new(mm.config(dir.path(), 0)).unwrap();
    *mm.state.fail.lock().unwrap() = Some("websocket".into());
    let stop = tokio_util::sync::CancellationToken::new();
    let child_stop = stop.clone();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let task = tokio::spawn(async move {
        client.run(tx, child_stop).await;
    });
    wait(|| mm.state.attempts.lock().unwrap().len() == 3).await;
    *mm.state.fail.lock().unwrap() = None;
    wait(|| mm.state.connections.load(Ordering::SeqCst) == 1).await;
    mm.close();
    wait(|| mm.state.connections.load(Ordering::SeqCst) == 2).await;
    let times = mm.state.attempts.lock().unwrap().clone();
    for (pair, expected) in times.windows(2).zip([1.0, 2.0, 4.0, 1.0]) {
        let elapsed = pair[1].duration_since(pair[0]).as_secs_f64();
        assert!(
            elapsed >= expected && elapsed < expected + 0.75,
            "retry delay {elapsed}, expected {expected}"
        );
    }
    assert_eq!(times.len(), 5);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn socket_loss_mid_backfill_does_not_advance_past_held_history() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let config = mm.config(dir.path(), 0);
    state::save(&config.state_file(), &post("p0", 100)).unwrap();
    *mm.state.posts.lock().unwrap() = vec![post("history", 200)];
    mm.state.hold.store(true, Ordering::SeqCst);
    let mut run = mm.start(config.clone()).await;
    wait(|| mm.state.backfills.load(Ordering::SeqCst) == 1).await;
    mm.send(&post("live", 300));
    mm.close();
    run.quiet().await;
    assert_eq!(state::load(&config.state_file()).unwrap().post_id, "p0");
    mm.state.gate.add_permits(1);
    assert_eq!(run.receive().await.post.id, "history");
    assert_eq!(run.receive().await.post.id, "live");
}
#[tokio::test]
async fn websocket_url_swaps_only_a_leading_http_scheme() {
    let mm = Fake::new().await;
    let dir = tempdir();
    let mut config = mm.config(dir.path(), 0);
    // REST accepts a case-insensitive scheme, so the websocket must too.
    config.url = config.url.replacen("http", "HTTP", 1);
    let _run = mm.start(config).await;
    assert_eq!(mm.state.connections.load(Ordering::SeqCst), 1);
}
