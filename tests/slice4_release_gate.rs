#[test]
fn slice_four_release_gate_is_local_only_and_preserves_future_handoffs() {
    let guide = include_str!("../docs/guides/testing-kiteframe.md");
    let handoff = include_str!("../docs/reference/context-and-event-ingress.md");

    for required in [
        "## Slice 4 provider-neutral release gate",
        "No live network, provider credential, OAuth flow, provider action, Python host, editor, or worker lease is required",
        "Slice 5 through Slice 8 handoff",
    ] {
        assert!(
            guide.contains(required) || handoff.contains(required),
            "missing Slice 4 release-gate handoff: {required}"
        );
    }
}
