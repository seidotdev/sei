use sei_types::id::*;

#[test]
fn entity_id_accepts_valid_and_rejects_malformed_matrix() {
    macro_rules! verify {
        ($kind:ty, $prefix:literal) => {{
            let valid = concat!($prefix, "_01ARZ3NDEKTSV4RRFFQ69G5FAV");
            let id = valid.parse::<$kind>().unwrap();
            assert_eq!(id.to_string(), valid);
            assert_eq!(serde_json::to_value(id).unwrap(), valid);
            assert_eq!(serde_json::from_value::<$kind>(valid.into()).unwrap(), id);
            for bad in [
                valid.replace($prefix, "bad"),
                valid.replace("01AR", "81AR"),
                valid.replace("01AR", "O1AR"),
                format!("../{valid}"),
                valid[..valid.len() - 1].to_owned(),
            ] {
                assert!(bad.parse::<$kind>().is_err(), "{bad}");
                assert!(serde_json::from_value::<$kind>(bad.into()).is_err());
            }
        }};
    }
    verify!(SpaceId, "spc");
    verify!(HostId, "hst");
    verify!(DeviceId, "dev");
    verify!(ProjectId, "prj");
    verify!(ProjectHostId, "phs");
    verify!(WorkspaceId, "wks");
    verify!(CheckoutId, "chk");
    verify!(ExternalLinkId, "lnk");
    verify!(AgentId, "agt");
    verify!(PhysicalSessionId, "psn");
    verify!(EventId, "evt");
    verify!(CheckpointId, "cpk");
    verify!(GateId, "gat");
    verify!(ConnectorId, "con");
    verify!(ChannelBindingId, "chn");
    verify!(WorkItemId, "wrk");
    verify!(WorkspaceSurfaceId, "srf");
    verify!(QueueItemId, "que");
}

#[test]
fn entity_id_monotonic_generation_orders_within_same_ms() {
    let now = 1_500_000_000_000;
    let mut source = IdGenerator::default();
    let mut previous = EventId::generate_at(&mut source, now, || [42; 10]).unwrap();
    for _ in 1..1000 {
        let next = EventId::generate_at(&mut source, now, || [42; 10]).unwrap();
        assert!(next > previous);
        previous = next;
    }
}
