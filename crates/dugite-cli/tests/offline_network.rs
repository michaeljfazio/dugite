//! The offline commands that write an address need its network, as in cardano-cli 11.7.0.0. The
//! expected addresses are what it printed for the keys of `fixtures/key_types`.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

const TESTNET: [&str; 4] = [
    "addr_test1vrryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsxuklhe",
    "stake_test1urryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsx5g8qn",
    "581de0c6426ad69afc984bea082655f2f00522a7eb1c6c1efdbc18a7cf4d86",
    "63c030627e221fa3f71f14ff17e9ad60a933804aaec97e98d2ef17f5c74c2457#0",
];
const MAINNET: [&str; 4] = [
    "addr1v8ryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsa5zrcu",
    "stake1u8ryy6kknt7fsjl2pqn9tuhsq53206cuds00m0qc5l85mpsp7z9yw",
    "581de1c6426ad69afc984bea082655f2f00522a7eb1c6c1efdbc18a7cf4d86",
    "761ef0d014da6985b45522faaf631d6388953edf4b096bfb779c57a131acb070#0",
];
const COMMANDS: [&str; 4] = [
    "address build --payment-verification-key-file PaymentVerificationKeyShelley_ed25519",
    "stake-address build --stake-verification-key-file StakeVerificationKeyShelley_ed25519",
    "stake-pool registration-certificate --out-file OUT --pledge 1 --cost 1 --margin 0 \
     --cold-verification-key-file StakePoolVerificationKey_ed25519 \
     --vrf-verification-key-file VrfVerificationKey_PraosVRF \
     --reward-account-verification-key-file StakeVerificationKeyShelley_ed25519 \
     --pool-owner-verification-key-file StakeVerificationKeyShelley_ed25519",
    "genesis initial-txin --verification-key-file GenesisUTxOVerificationKey_ed25519",
];

fn keys() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let recorded: Value =
        serde_json::from_str(include_str!("fixtures/key_types/cardano-cli-11.7.json")).unwrap();
    for (kind, cbor_hex) in recorded["keys"].as_object().unwrap() {
        let key = serde_json::json!({"type": kind, "description": "", "cborHex": cbor_hex});
        std::fs::write(dir.path().join(kind), key.to_string()).unwrap();
    }
    dir
}

/// What the command printed and wrote, or the error.
fn run(dir: &Path, command: &str, network: &str, variable: Option<&str>) -> Result<String, String> {
    let out = dir.join("OUT");
    let _ = std::fs::remove_file(&out);
    let mut cli = Command::new(env!("CARGO_BIN_EXE_dugite-cli"));
    cli.args(command.split_whitespace())
        .args(network.split_whitespace())
        .env_remove("CARDANO_NODE_NETWORK_ID")
        .current_dir(dir);
    if let Some(value) = variable {
        cli.env("CARDANO_NODE_NETWORK_ID", value);
    }
    let output = cli.output().unwrap();
    if !output.status.success() {
        assert!(!out.exists(), "{command} {network}");
        return Err(String::from_utf8(output.stderr).unwrap());
    }
    let printed = String::from_utf8(output.stdout).unwrap();
    Ok(printed + &std::fs::read_to_string(out).unwrap_or_default())
}

#[test]
fn an_address_has_the_network_that_was_given() {
    let dir = keys();
    for (network, variable, expected) in [
        ("--mainnet", None, MAINNET),
        ("--mainnet", Some("42"), MAINNET),
        ("--testnet-magic 1", None, TESTNET),
        ("--testnet-magic 1", Some("mainnet"), TESTNET),
        // cardano-cli goes by the option, not by the number
        ("--testnet-magic 764824073", None, TESTNET),
        ("--testnet-magic 4294967295", None, TESTNET),
        ("", Some("mainnet"), MAINNET),
        ("", Some("42"), TESTNET),
        ("", Some("764824073"), TESTNET),
    ] {
        for (command, expected) in COMMANDS.iter().zip(expected) {
            let ours = run(dir.path(), command, network, variable).unwrap();
            assert!(
                ours.contains(expected),
                "{command} {network} {variable:?}: {ours}"
            );
        }
    }
}

#[test]
fn an_address_without_a_network_is_refused() {
    let dir = keys();
    for command in COMMANDS {
        for (network, variable, reason) in [
            ("", None, "Missing: (--mainnet | --testnet-magic NATURAL)"),
            ("", Some("x"), "CARDANO_NODE_NETWORK_ID is invalid: x"),
            ("--testnet-magic 4294967296", None, "4294967296"),
            ("--mainnet --testnet-magic 1", None, "cannot be used with"),
        ] {
            let error = run(dir.path(), command, network, variable).unwrap_err();
            assert!(error.contains(reason), "{command} {network}: {error}");
        }
    }
}

/// dugite's own options stay, without a default.
#[test]
fn the_own_network_options_still_work() {
    let dir = keys();
    for (command, option, expected) in [
        (0, "--network testnet", TESTNET),
        (0, "--network mainnet", MAINNET),
        (1, "--network testnet", TESTNET),
        (1, "--network mainnet", MAINNET),
        (2, "--testnet", TESTNET),
    ] {
        let ours = run(dir.path(), COMMANDS[command], option, None).unwrap();
        assert!(ours.contains(expected[command]), "{option}: {ours}");
    }
    let error = run(dir.path(), COMMANDS[1], "--network mainnnet", None).unwrap_err();
    assert!(error.contains("invalid --network value"), "{error}");
}

/// The address of a Byron key, from the same options and variable as cardano-cli 11.7.0.0, which
/// printed these for a key made for this test.
#[test]
fn a_byron_address_needs_its_network() {
    const KEY: &str = "58807085d178a2ff187c3b934aaf68a7b3e98b5edd4cab40ba668b49edf56c469352\
         f7b41d66797ebdc6b686091479bc5805135c05f12f949b1f9165ade255d49e5e3796687dbf1e000251a5b4a65\
         28855c76608bcf1d6b23ca5cf46f3b74087999886a5bce04d638044b09b802f4da8c37bd36800e0f470867426\
         5b9ab1f5e54951";
    const MAINNET: &str = "Ae2tdPwUPEZ7i5YNrXrPxaMWjwT8SQmaLz4ytYvJfpsgza1yT8aQC7sadzZ";
    const MAGIC_1: &str = "FHnt4NL7yPXwh7T6KC1NNv5rNtDEQYSnLGuhLkxFcwtrUTFd9zEe3U9N4tdVeAL";
    const MAINNET_MAGIC_AS_A_TESTNET: &str =
        "2cWKMJemoBakJLTaExmsgrDQ7BhNA6YfrPBdwXfxLWPpLuHT17PjqTqZTCo6LmcoSU1Cd";
    let dir = tempfile::tempdir().unwrap();
    let kind = "PaymentSigningKeyByron_ed25519_bip32";
    let key = serde_json::json!({"type": kind, "description": "", "cborHex": KEY});
    std::fs::write(dir.path().join("KEY"), key.to_string()).unwrap();
    let address = |network: &str, variable: Option<&str>| {
        let command = "byron key signing-key-address --secret KEY";
        run(dir.path(), command, network, variable).map(|printed| printed.trim_end().to_owned())
    };
    for (network, variable, expected) in [
        ("--mainnet", None, MAINNET),
        ("--testnet-magic 1", None, MAGIC_1),
        (
            "--testnet-magic 764824073",
            None,
            MAINNET_MAGIC_AS_A_TESTNET,
        ),
        ("", Some("mainnet"), MAINNET),
        ("", Some("1"), MAGIC_1),
        ("--mainnet", Some("1"), MAINNET),
        ("--testnet-magic 1", Some("mainnet"), MAGIC_1),
    ] {
        assert_eq!(
            address(network, variable).as_deref(),
            Ok(expected),
            "{network} {variable:?}"
        );
    }
    let error = address("", None).unwrap_err();
    assert!(error.contains("--mainnet | --testnet-magic"), "{error}");
    address("--mainnet --testnet-magic 1", None).unwrap_err();
    address("", Some("")).unwrap_err();
    // cardano-cli takes 2^32 for 0.
    let error = address("", Some("4294967296")).unwrap_err();
    assert!(error.contains("too large"), "{error}");
}
