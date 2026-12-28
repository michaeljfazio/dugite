//! A Dijkstra block for tests that need one with transactions of their own: the header is a
//! real one, whose body hash is then not that of the block.

const EMPTY: &[u8] = include_bytes!("../fixtures/dijkstra/dijkstra_131760054.cbor");

/// `[8, [header, [transactions, null, null]]]`
pub fn block(transactions: &[Vec<u8>]) -> Vec<u8> {
    assert!(transactions.len() < 24);
    let body = EMPTY.len() - 4;
    assert_eq!(EMPTY[body..], [0x83, 0x80, 0xf6, 0xf6]);
    let mut block = EMPTY[..body].to_vec();
    block.extend([0x83, 0x80 | transactions.len() as u8]);
    transactions.iter().for_each(|t| block.extend(t));
    block.extend([0xf6, 0xf6]);
    block
}

/// A valid transaction in a block: `[body, witnesses, auxiliary data / null, true]`.
pub fn tx(body: &[u8], witnesses: &[u8], aux: Option<&[u8]>) -> Vec<u8> {
    [&[0x84], body, witnesses, aux.unwrap_or(&[0xf6]), &[0xf5]].concat()
}
