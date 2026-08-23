use kiteframe::{AgentCommandId, ContextRetrySchedule};
use uuid::Uuid;

#[test]
fn retry_jitter_is_deterministic_capped_and_identity_scoped() {
    let command =
        AgentCommandId::new(Uuid::parse_str("019ff3d8-9d86-7de0-9070-0f0185d5f413").unwrap());
    let same = ContextRetrySchedule::for_command(&command, 2).expect("valid attempt");
    assert_eq!(
        same,
        ContextRetrySchedule::for_command(&command, 2).unwrap()
    );
    assert!((1..=300).contains(&same.retry_after_seconds));
    assert_ne!(
        same,
        ContextRetrySchedule::for_command(&command, 3).expect("next attempt"),
    );
    assert!(ContextRetrySchedule::for_command(&command, 4).is_err());
}
