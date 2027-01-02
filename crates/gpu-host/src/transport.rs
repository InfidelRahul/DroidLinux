//! Versioned shared-memory GPU command-ring transport contract (`DLGC` v1).
//!
//! Defines explicit, typed, pointer-free framing and power-of-two ring-buffer
//! indexing for future Bionic-isolated GPU command transport between guest
//! graphics producers and a host GPU worker daemon.
//!
//! **Status:** Contract and unit-tested math only. `gpu-host` keeps
//! `proxy_status = "stub"` until a live host GPU worker binds and passes
//! end-to-end device verification.

use std::fmt;

pub const CMD_MAGIC: [u8; 4] = *b"DLGC";
pub const CMD_VERSION: u16 = 1;
pub const CMD_HEADER_BYTES: usize = 24;
pub const MAX_CMD_PAYLOAD_BYTES: u32 = 4 * 1024 * 1024; // 4 MiB per command

pub const FLAG_HAS_ACQUIRE_FENCE: u32 = 1 << 0;
pub const FLAG_WANTS_RELEASE_FENCE: u32 = 1 << 1;

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuOpcode {
    Ping = 1,
    QueryCaps = 2,
    CreateResource = 3,
    DestroyResource = 4,
    SubmitCommands = 5,
    Present = 6,
}

impl GpuOpcode {
    pub fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self::Ping),
            2 => Some(Self::QueryCaps),
            3 => Some(Self::CreateResource),
            4 => Some(Self::DestroyResource),
            5 => Some(Self::SubmitCommands),
            6 => Some(Self::Present),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    BadMagic,
    UnsupportedVersion(u16),
    UnknownOpcode(u16),
    PayloadTooLarge(u32),
    InvalidCapacity(usize),
    RingFull,
    RingEmpty,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "invalid DLGC command magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported DLGC version {v}"),
            Self::UnknownOpcode(op) => write!(f, "unknown DLGC opcode {op}"),
            Self::PayloadTooLarge(n) => write!(f, "DLGC payload {n} exceeds {MAX_CMD_PAYLOAD_BYTES}"),
            Self::InvalidCapacity(c) => write!(f, "ring capacity {c} must be a non-zero power of two"),
            Self::RingFull => write!(f, "DLGC command ring is full"),
            Self::RingEmpty => write!(f, "DLGC command ring is empty"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Pointer-free 24-byte little-endian command header referencing explicit
/// shared-resource handles rather than raw virtual addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmdHeader {
    pub opcode: GpuOpcode,
    pub seq: u32,
    pub resource_handle: u32,
    pub payload_len: u32,
    pub flags: u32,
}

impl CmdHeader {
    pub fn encode(&self) -> Result<[u8; CMD_HEADER_BYTES], TransportError> {
        if self.payload_len > MAX_CMD_PAYLOAD_BYTES {
            return Err(TransportError::PayloadTooLarge(self.payload_len));
        }
        let mut out = [0u8; CMD_HEADER_BYTES];
        out[0..4].copy_from_slice(&CMD_MAGIC);
        out[4..6].copy_from_slice(&CMD_VERSION.to_le_bytes());
        out[6..8].copy_from_slice(&(self.opcode as u16).to_le_bytes());
        out[8..12].copy_from_slice(&self.seq.to_le_bytes());
        out[12..16].copy_from_slice(&self.resource_handle.to_le_bytes());
        out[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        out[20..24].copy_from_slice(&self.flags.to_le_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8; CMD_HEADER_BYTES]) -> Result<Self, TransportError> {
        if bytes[0..4] != CMD_MAGIC {
            return Err(TransportError::BadMagic);
        }
        let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
        if ver != CMD_VERSION {
            return Err(TransportError::UnsupportedVersion(ver));
        }
        let raw_op = u16::from_le_bytes([bytes[6], bytes[7]]);
        let opcode = GpuOpcode::from_u16(raw_op).ok_or(TransportError::UnknownOpcode(raw_op))?;
        let payload_len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        if payload_len > MAX_CMD_PAYLOAD_BYTES {
            return Err(TransportError::PayloadTooLarge(payload_len));
        }
        Ok(Self {
            opcode,
            seq: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            resource_handle: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            payload_len,
            flags: u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
        })
    }
}

/// Bounded SPSC ring-index tracker (monotonic wrapping `u32` head/tail).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RingCursor {
    capacity: usize,
    mask: usize,
    head: u32,
    tail: u32,
}

impl RingCursor {
    pub fn new(capacity: usize) -> Result<Self, TransportError> {
        if capacity == 0 || !capacity.is_power_of_two() || capacity > (u32::MAX as usize) / 2 {
            return Err(TransportError::InvalidCapacity(capacity));
        }
        Ok(Self {
            capacity,
            mask: capacity - 1,
            head: 0,
            tail: 0,
        })
    }

    pub fn used(&self) -> usize {
        self.tail.wrapping_sub(self.head) as usize
    }

    pub fn push_slot(&mut self) -> Result<usize, TransportError> {
        if self.used() >= self.capacity {
            return Err(TransportError::RingFull);
        }
        let slot = (self.tail as usize) & self.mask;
        self.tail = self.tail.wrapping_add(1);
        Ok(slot)
    }

    pub fn pop_slot(&mut self) -> Result<usize, TransportError> {
        if self.used() == 0 {
            return Err(TransportError::RingEmpty);
        }
        let slot = (self.head as usize) & self.mask;
        self.head = self.head.wrapping_add(1);
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips_and_rejects_bad_frames() {
        let hdr = CmdHeader {
            opcode: GpuOpcode::Present,
            seq: 42,
            resource_handle: 7,
            payload_len: 128,
            flags: FLAG_HAS_ACQUIRE_FENCE | FLAG_WANTS_RELEASE_FENCE,
        };
        let encoded = hdr.encode().unwrap();
        assert_eq!(CmdHeader::decode(&encoded).unwrap(), hdr);

        let mut bad_magic = encoded;
        bad_magic[0] = b'X';
        assert_eq!(CmdHeader::decode(&bad_magic), Err(TransportError::BadMagic));

        let mut bad_ver = encoded;
        bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
        assert_eq!(
            CmdHeader::decode(&bad_ver),
            Err(TransportError::UnsupportedVersion(99))
        );

        let mut bad_op = encoded;
        bad_op[6..8].copy_from_slice(&250u16.to_le_bytes());
        assert_eq!(
            CmdHeader::decode(&bad_op),
            Err(TransportError::UnknownOpcode(250))
        );

        let too_big = CmdHeader {
            payload_len: MAX_CMD_PAYLOAD_BYTES + 1,
            ..hdr
        };
        assert_eq!(
            too_big.encode(),
            Err(TransportError::PayloadTooLarge(MAX_CMD_PAYLOAD_BYTES + 1))
        );
    }

    #[test]
    fn ring_cursor_enforces_bounds_and_wraps() {
        assert_eq!(RingCursor::new(3), Err(TransportError::InvalidCapacity(3)));
        let mut r = RingCursor::new(4).unwrap();
        assert_eq!(r.pop_slot(), Err(TransportError::RingEmpty));
        for i in 0..4 {
            assert_eq!(r.push_slot().unwrap(), i);
        }
        assert_eq!(r.push_slot(), Err(TransportError::RingFull));
        assert_eq!(r.pop_slot().unwrap(), 0);
        assert_eq!(r.pop_slot().unwrap(), 1);
        assert_eq!(r.push_slot().unwrap(), 0);
        assert_eq!(r.push_slot().unwrap(), 1);
        assert_eq!(r.used(), 4);
    }
}
