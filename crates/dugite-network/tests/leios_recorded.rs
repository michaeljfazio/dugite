//! The messages that a cardano-node 12.0.1 sent are read, and ours that say the same are its
//! bytes. See `fixtures/cardano-node-12.0.1-leios/README.md`.

use dugite_network::protocol::{leios_fetch, leios_notify};
use leios_fetch::LeiosFetchState as Fetch;
use leios_notify::LeiosNotifyState as Notify;

fn recorded(name: &str) -> Vec<u8> {
    let folder = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/cardano-node-12.0.1-leios/"
    );
    std::fs::read(format!("{folder}{name}")).unwrap()
}

#[test]
fn recorded_notifications() {
    for name in [
        "notify-announcement",
        "notify-body",
        "notify-one-vote",
        "notify-transactions",
        "notify-two-votes",
    ] {
        let bytes = recorded(name);
        let message = leios_notify::decode_message(Notify::Busy, &bytes).expect(name);
        assert_eq!(leios_notify::encode_message(&message), bytes, "{name}");
    }
}

#[test]
fn recorded_fetches() {
    for (state, name) in [
        (Fetch::Idle, "fetch-body-request"),
        (Fetch::Block, "fetch-body-of-6"),
        (Fetch::Block, "fetch-body-of-78"),
        (Fetch::Idle, "fetch-transactions-request"),
        (Fetch::Transactions, "fetch-6-transactions"),
        (Fetch::Transactions, "fetch-57-transactions"),
    ] {
        let bytes = recorded(name);
        let message = leios_fetch::decode_message(state, &bytes).expect(name);
        assert_eq!(leios_fetch::encode_message(&message), bytes, "{name}");
    }
}
