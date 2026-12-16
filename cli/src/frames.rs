use crate::error::{OrcError, Result};

/// Orca terminal stream frames: a 16-byte little-endian header `0x74, version 1, opcode, 0, u32 streamId,
/// u32 seq high, u32 seq low`, then the payload.
pub mod opcode {
    pub const OUTPUT: u8 = 1;
    pub const SNAPSHOT_START: u8 = 2;
    pub const SNAPSHOT_CHUNK: u8 = 3;
    pub const SNAPSHOT_END: u8 = 4;
    pub const RESIZED: u8 = 5;
    pub const ERROR: u8 = 6;
    pub const INPUT: u8 = 7;
    pub const SUBSCRIBE: u8 = 9;
    pub const SNAPSHOT_REQUEST: u8 = 11;
    pub const METADATA: u8 = 12;
    pub const CLAIM_VIEWPORT: u8 = 14;
    pub const OUTPUT_SPAN: u8 = 15;
    pub const INPUT_REFUSED: u8 = 17;
    pub const PROGRAM_STATUS: u8 = 18;
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub opcode: u8,
    pub stream: u32,
    pub seq: u64,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(opcode: u8, stream: u32, payload: Vec<u8>) -> Self {
        Frame { opcode, stream, seq: 0, payload }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 16 || bytes[0] != 0x74 || bytes[1] != 1 {
            return Err(OrcError::new("Unsupported runtime terminal frame."));
        }
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        Ok(Frame { opcode: bytes[2], stream: word(4), seq: (word(8) as u64) << 32 | word(12) as u64, payload: bytes[16..].to_vec() })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.payload.len());
        out.extend_from_slice(&[0x74, 1, self.opcode, 0]);
        out.extend_from_slice(&self.stream.to_le_bytes());
        out.extend_from_slice(&((self.seq >> 32) as u32).to_le_bytes());
        out.extend_from_slice(&(self.seq as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}
