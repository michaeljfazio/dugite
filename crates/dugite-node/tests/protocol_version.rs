use dugite_node::config::{NodeConfig, HIGHEST_PROTOCOL_VERSION};
use dugite_node::forge::BlockProducerConfig;
use dugite_primitives::block::ProtocolVersion;

/// The highest version is one constant, 11 until dugite follows a Dijkstra chain, and no
/// configuration changes it (cardano-node 12.0.1 `Protocol/Cardano.hs` L186 has a literal).
#[test]
fn the_configuration_does_not_decide_the_highest_protocol_version() {
    for json in [
        "{}",
        r#"{"ExperimentalHardForksEnabled": false}"#,
        r#"{"ExperimentalHardForksEnabled": true}"#,
        r#"{"TestDijkstraHardForkAtEpoch": 0}"#,
    ] {
        let config: NodeConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            config.node_protocol_version(),
            ProtocolVersion {
                major: HIGHEST_PROTOCOL_VERSION,
                minor: 0
            },
            "{json}"
        );
        assert_eq!(
            config.max_major_protocol_version(),
            HIGHEST_PROTOCOL_VERSION,
            "{json}"
        );
    }
}

/// The forge's default is a version this node supports.
#[test]
fn the_default_producer_config_is_within_the_highest_version() {
    let config = BlockProducerConfig::default();
    assert_eq!(config.protocol_version.major, 11);
    assert!(config.protocol_version.major <= HIGHEST_PROTOCOL_VERSION);
}
