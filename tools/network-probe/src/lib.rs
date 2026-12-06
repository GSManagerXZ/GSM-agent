use sha2::{Digest, Sha256};

pub const PLUGIN_ID: &str = "tools.network-probe";
pub const DATA_SIZE: usize = 512 * 1024;
pub const CHUNK_SIZE: usize = 16 * 1024;
pub const CONTENT: &[u8] = b"gsm-network-probe\n";
pub const SSE_EVENTS: [&[u8]; 2] = [
    b"event: probe\ndata: one\n\n",
    b"event: probe\ndata: two\n\n",
];
pub const RECEIPT_HEADER: &str = "x-gsm-probe-sha256";

pub fn fill_data(offset: usize, bytes: &mut [u8]) {
    for (index, byte) in bytes.iter_mut().enumerate() {
        let position = index + offset;
        *byte = ((position ^ (position >> 7) ^ (position >> 15)) % 251) as u8;
    }
}

pub fn fixture_digest() -> [u8; 32] {
    let mut digest = Sha256::new();
    let mut bytes = [0; CHUNK_SIZE];
    for offset in (0..DATA_SIZE).step_by(CHUNK_SIZE) {
        let count = (DATA_SIZE - offset).min(bytes.len());
        fill_data(offset, &mut bytes[..count]);
        digest.update(&bytes[..count]);
    }
    digest.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_bytes_are_independent_of_chunk_boundaries() {
        let mut data = vec![0; DATA_SIZE];
        for (index, block) in data.chunks_mut(731).enumerate() {
            fill_data(index * 731, block);
        }
        assert_eq!(fixture_digest(), <[u8; 32]>::from(Sha256::digest(data)));
    }
}
