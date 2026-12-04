//! The offline readers must accept the indefinite (`9f`/`bf .. ff`) framing that
//! cardano-ledger's `encodeMap` / `encodeSet` write above 23 entries
//! (`Encoder.hs` L430-444, L479-490, cardano-ledger-binary rev 95b369053fd3),
//! which is what `cardano-cli` produces for a vote file with 24 voters or a
//! proposal that removes 24 committee members.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_dugite-cli");

fn run_json(args: &[&str]) -> serde_json::Value {
    let out = Command::new(BIN)
        .args(args)
        .output()
        .expect("run dugite-cli");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON on stdout")
}

fn envelope(dir: &std::path::Path, name: &str, ty: &str, cbor: &[u8]) -> String {
    let path = dir.join(name);
    std::fs::write(
        &path,
        serde_json::json!({"type": ty, "description": "", "cborHex": hex::encode(cbor)})
            .to_string(),
    )
    .unwrap();
    path.to_string_lossy().into_owned()
}

/// A CBOR map or array header for `n` entries, framed as `variableMapLenEncoding` /
/// `variableListLenEncoding` do: definite to 23, indefinite above.
fn header(major: u8, n: usize) -> Vec<u8> {
    if n <= 23 {
        vec![major | n as u8]
    } else {
        vec![major | 0x1f]
    }
}

fn close(n: usize, out: &mut Vec<u8>) {
    if n > 23 {
        out.push(0xff);
    }
}

fn cred(i: usize) -> Vec<u8> {
    let mut v = vec![0x82, 0x00, 0x58, 0x1c];
    v.extend([i as u8; 28]);
    v
}

#[test]
fn vote_view_reads_every_voter_and_action_at_every_size() {
    let dir = tempfile::tempdir().unwrap();
    for n in [1usize, 23, 24] {
        // Map<Voter, Map<GovActionId, [vote, null]>>
        let mut cbor = header(0xa0, n);
        for v in 0..n {
            cbor.extend([0x82, 0x02, 0x58, 0x1c]); // DRep key voter
            cbor.extend([v as u8; 28]);
            cbor.extend(header(0xa0, n));
            for a in 0..n {
                cbor.extend([0x82, 0x58, 0x20]);
                cbor.extend([a as u8; 32]);
                cbor.push(a as u8); // index
                cbor.extend([0x82, 0x01, 0xf6]); // Yes, no anchor
            }
            close(n, &mut cbor);
        }
        close(n, &mut cbor);
        let file = envelope(
            dir.path(),
            "vote.json",
            "Governance voting procedures",
            &cbor,
        );
        let json = run_json(&["governance", "vote", "view", "--vote-file", &file]);
        let voters = json.as_object().unwrap();
        assert_eq!(voters.len(), n, "{n} voters");
        for actions in voters.values() {
            assert_eq!(actions.as_object().unwrap().len(), n, "{n} actions");
        }
    }
}

#[test]
fn action_view_reads_update_committee_and_withdrawals_at_every_size() {
    let dir = tempfile::tempdir().unwrap();
    for n in [1usize, 23, 24] {
        let proposal = |action: Vec<u8>| {
            // ProposalProcedure = [deposit, return account, action, anchor]
            let mut c = vec![0x84, 0x1a, 0x3b, 0x9a, 0xca, 0x00, 0x58, 0x1d, 0xe0];
            c.extend([0x11; 28]);
            c.extend(action);
            c.extend([0x82, 0x60]); // anchor: ["", hash]
            c.extend([0x58, 0x20]);
            c.extend([0x22; 32]);
            c
        };

        // UpdateCommittee: [4, null, Set removed, Map added, threshold]
        let mut action = vec![0x85, 0x04, 0xf6, 0xd9, 0x01, 0x02];
        action.extend(header(0x80, n));
        for i in 0..n {
            action.extend(cred(i));
        }
        close(n, &mut action);
        action.extend(header(0xa0, n));
        for i in 0..n {
            action.extend(cred(100 + i));
            action.push(0x18);
            action.push(50);
        }
        close(n, &mut action);
        action.extend([0xd8, 0x1e, 0x82, 0x02, 0x03]);
        let file = envelope(
            dir.path(),
            "uc.json",
            "Governance proposal",
            &proposal(action),
        );
        let json = run_json(&["governance", "action", "view", "--action-file", &file]);
        let contents = json["governance action"]["contents"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("no contents in {json}"));
        assert_eq!(contents[1].as_array().unwrap().len(), n, "{n} removed");
        assert_eq!(contents[2].as_object().unwrap().len(), n, "{n} added");

        // TreasuryWithdrawals: [2, Map account coin, null]
        let mut action = vec![0x83, 0x02];
        action.extend(header(0xa0, n));
        for i in 0..n {
            action.extend([0x58, 0x1d, 0xe0]);
            action.extend([i as u8; 28]);
            action.push(0x01);
        }
        close(n, &mut action);
        action.push(0xf6);
        let file = envelope(
            dir.path(),
            "tw.json",
            "Governance proposal",
            &proposal(action),
        );
        let json = run_json(&["governance", "action", "view", "--action-file", &file]);
        let contents = json["governance action"]["contents"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| panic!("no contents in {json}"));
        assert_eq!(contents[0].as_array().unwrap().len(), n, "{n} withdrawals");
    }
}
