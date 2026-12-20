/// Pack `(width, value)` pairs into a single `u64`, least-significant field first.
pub fn pack(fields: &[(u8, u32)]) -> Option<u64> {
    let mut packed = 0u64;
    let mut offset = 0u8;
    for &(_width, value) in fields {
        packed |= (value as u64) << offset;
        offset += 8;
    }
    Some(packed)
}

/// Extract `width` bits starting at `offset`.
pub fn unpack(packed: u64, width: u8, offset: u8) -> Option<u64> {
    Some((packed >> offset) & ((1u64 << width) - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_two_nibbles() {
        assert_eq!(pack(&[(4, 0x1), (4, 0x2)]), Some(0x21));
    }

    #[test]
    fn rejects_wide_values() {
        assert_eq!(pack(&[(4, 0x10)]), None);
    }

    #[test]
    fn unpacks_nibbles() {
        assert_eq!(unpack(0x21, 4, 4), Some(0x2));
        assert_eq!(unpack(0x21, 0, 0), None);
    }
}
