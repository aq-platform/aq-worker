use super::*;
fn session() -> SessionIdentity {
    SessionIdentity::Central {
        authority_id: Uuid::from_u128(1),
        session_id: Uuid::from_u128(2),
        generation: 1,
    }
}
#[test]
fn independent_permit_is_exact_and_expiring() {
    let s = session();
    let digest = Digest::of(b"manifest");
    let p = ExecutionPermit {
        session: s.clone(),
        manifest_digest: digest.clone(),
        sequence: 1,
        issued_boot_ms: 100,
        expires_boot_ms: 200,
    };
    assert!(p.validate_at(&s, &digest, 100).is_ok());
    assert!(p.validate_at(&s, &digest, 200).is_err());
    assert!(p.validate_at(&s, &digest, 99).is_err());
    assert!(p.validate_at(&s, &Digest::of(b"changed"), 100).is_err());
    let other = SessionIdentity::Central {
        authority_id: Uuid::from_u128(3),
        session_id: Uuid::from_u128(2),
        generation: 1,
    };
    assert!(p.validate_at(&other, &digest, 100).is_err());
    let mut empty = p;
    empty.expires_boot_ms = empty.issued_boot_ms;
    assert!(
        empty.validate_at(&s, &digest, 100).is_err(),
        "an empty window is refused"
    );
}
/// P16: the permit window is the worker's absence tolerance; 0 (or an interactive lease)
/// leaves it to the grant deadline the caller checks.
#[test]
fn permit_window_is_the_worker_absence_tolerance() {
    let session = session();
    let digest = Digest::of(b"manifest");
    let mut permit = ExecutionPermit {
        session: session.clone(),
        manifest_digest: digest.clone(),
        sequence: 1,
        issued_boot_ms: 100,
        expires_boot_ms: 100 + 600_000,
    };
    let mut limits = aq_session_protocol::ResourceLimits {
        memory_bytes: 1,
        cpu_millis: 1,
        process_limit: 1,
        wall_time_ms: 14_400_000,
        stop_grace_ms: 0,
        worker_absence_ms: Some(600_000),
    };
    let cap = absence_cap(&limits);
    assert!(permit.validate_window(&session, &digest, 100, cap).is_ok());
    permit.expires_boot_ms += 1;
    assert!(permit.validate_window(&session, &digest, 100, cap).is_err());
    for absent in [None, Some(0)] {
        limits.worker_absence_ms = absent;
        assert_eq!(absence_cap(&limits), None);
    }
    permit.expires_boot_ms = 100 + 14_400_000;
    assert!(permit.validate_window(&session, &digest, 100, None).is_ok());
    assert!(
        permit
            .validate_window(&session, &digest, permit.expires_boot_ms, None)
            .is_err(),
        "the uncapped permit still expires"
    );
}
/// The worker issues each permit to the tolerance, never past the grant deadline.
#[test]
fn permit_until_follows_the_tolerance_and_the_deadline() {
    let mut limits = aq_session_protocol::ResourceLimits {
        memory_bytes: 1,
        cpu_millis: 1,
        process_limit: 1,
        wall_time_ms: 1,
        stop_grace_ms: 0,
        worker_absence_ms: None,
    };
    assert_eq!(limits.permit_until(1_000, 9_000), 9_000);
    limits.worker_absence_ms = Some(0);
    assert_eq!(limits.permit_until(1_000, 9_000), 9_000);
    limits.worker_absence_ms = Some(500);
    assert_eq!(limits.permit_until(1_000, 9_000), 1_500);
    assert_eq!(limits.permit_until(8_800, 9_000), 9_000);
}
#[test]
fn local_command_bounds_and_protected_environment() {
    let mut c = LocalCommand {
        executable: "/bin/true".into(),
        arguments: vec!["literal; $(text)".into()],
        environment: Default::default(),
    };
    c.validate().unwrap();
    c.environment
        .insert("LD_PRELOAD".into(), "untrusted".into());
    assert!(c.validate().is_err());
    c.environment.clear();
    c.arguments = vec!["x".repeat(4097)];
    assert!(c.validate().is_err());
}
