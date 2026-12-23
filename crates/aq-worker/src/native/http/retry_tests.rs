//! Exercise the shared native transport policy without network requests or real sleeps.
use super::{SAME_BACKOFF, SAME_TRIES, retry_same, retry_schedule};
use rand::{SeedableRng, rngs::StdRng};
use reqwest::{Response, StatusCode};
use std::time::Duration;

#[test]
fn native_transport_503_stops_at_eight_attempts_with_jittered_doubling() {
    assert_eq!(SAME_TRIES, 8);
    assert_eq!(
        SAME_BACKOFF,
        (Duration::from_millis(60), Duration::from_millis(480))
    );
    let mut schedules = Vec::new();
    for seed in 0..64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let (mut tries, mut sends, mut now) = (0, 1, 1_000_000_000);
        let mut waits = Vec::new();
        // Seven resends plus the initial send, even if the server keeps returning 503.
        for ceiling_ms in [60, 120, 240, 480, 480, 480, 480] {
            let wait = retry_schedule(
                StatusCode::SERVICE_UNAVAILABLE,
                &mut tries,
                u64::MAX,
                now,
                None,
                &mut rng,
            )
            .expect("503 must be retried before the eighth send");
            assert!(
                (Duration::from_millis(ceiling_ms / 2)..=Duration::from_millis(ceiling_ms))
                    .contains(&wait),
                "seed {seed}, resend {tries}: {wait:?}"
            );
            now += wait.as_nanos() as u64;
            sends += 1;
            assert_eq!(tries, sends - 1);
            waits.push(wait);
        }
        assert_eq!(sends, 8);
        for _ in 0..2 {
            assert_eq!(
                retry_schedule(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &mut tries,
                    u64::MAX,
                    now,
                    None,
                    &mut rng,
                ),
                None
            );
            assert_eq!(tries, 7, "exhaustion must not change the retry counter");
        }
        schedules.push(waits);
    }
    assert!(
        schedules.windows(2).any(|pair| pair[0] != pair[1]),
        "the waits must include jitter"
    );
}

#[test]
fn native_transport_503_retry_after_preserves_backoff_and_deadline() {
    let mut rng = StdRng::seed_from_u64(7);
    let now = 1_000_000_000;
    for after in [
        None,
        Some(Duration::ZERO),
        Some(Duration::from_millis(45)),
        Some(Duration::from_secs(1)),
    ] {
        let mut tries = 0;
        let wait = retry_schedule(
            StatusCode::SERVICE_UNAVAILABLE,
            &mut tries,
            u64::MAX,
            now,
            after,
            &mut rng,
        )
        .unwrap();
        assert!(wait >= Duration::from_millis(30));
        assert!(wait >= after.unwrap_or_default());
        assert!(wait <= Duration::from_millis(60).max(after.unwrap_or_default()));
    }
    // Retry-After exceeds the backoff cap, but never permits crossing the caller's deadline.
    for deadline in [now, now + 999_999_999, now + 1_000_000_000] {
        let mut tries = 0;
        assert_eq!(
            retry_schedule(
                StatusCode::SERVICE_UNAVAILABLE,
                &mut tries,
                deadline,
                now,
                Some(Duration::from_secs(1)),
                &mut rng
            ),
            None
        );
        assert_eq!(tries, 0);
    }
    let mut tries = 0;
    assert_eq!(
        retry_schedule(
            StatusCode::SERVICE_UNAVAILABLE,
            &mut tries,
            now + 1_000_000_001,
            now,
            Some(Duration::from_secs(1)),
            &mut rng
        ),
        Some(Duration::from_secs(1))
    );
    assert_eq!(tries, 1);
}

fn response(status: StatusCode, after: &str) -> Response {
    axum::http::Response::builder()
        .status(status)
        .header("retry-after", after)
        .body("")
        .unwrap()
        .into()
}

#[tokio::test(start_paused = true)]
async fn native_transport_503_honors_retry_after_header_without_real_sleep() {
    for seconds in [1, 2] {
        let response = response(StatusCode::SERVICE_UNAVAILABLE, &seconds.to_string());
        let (mut tries, mut sends) = (0, 1);
        let started = tokio::time::Instant::now();
        for resend in 1..8 {
            let before = tokio::time::Instant::now();
            assert!(retry_same(&response, &mut tries, u64::MAX, 0).await);
            sends += 1;
            assert_eq!(tries, resend);
            assert_eq!(before.elapsed(), Duration::from_secs(seconds));
        }
        let before = tokio::time::Instant::now();
        assert!(!retry_same(&response, &mut tries, u64::MAX, 0).await);
        assert_eq!(sends, 8);
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(started.elapsed(), Duration::from_secs(seconds * 7));
        let mut tries = 0;
        assert!(!retry_same(&response, &mut tries, seconds * 1_000_000_000, 0).await);
        assert_eq!(tries, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn native_transport_non_retryable_statuses_never_wait_or_consume_attempts() {
    let mut rng = StdRng::seed_from_u64(11);
    let started = tokio::time::Instant::now();
    for code in 100..600 {
        let status = StatusCode::from_u16(code).unwrap();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            continue;
        }
        let mut tries = 0;
        assert_eq!(
            retry_schedule(
                status,
                &mut tries,
                u64::MAX,
                0,
                Some(Duration::from_secs(1)),
                &mut rng
            ),
            None,
            "{status}"
        );
        assert!(
            !retry_same(&response(status, "1"), &mut tries, u64::MAX, 0).await,
            "{status}"
        );
        assert_eq!(tries, 0);
    }
    assert_eq!(started.elapsed(), Duration::ZERO);
}
