//! Header Obelisk adds to requests sent to the integration origins listed in server.toml.

/// The calling execution, set by Obelisk and reserved from components.
pub const EXECUTION_ID_HEADER: &str = "obelisk-int-execution-id";

/// Longest accepted header value, far above any real derived ID.
const MAX_LEN: usize = 1024;

/// Whether `value` is an Obelisk execution ID: `E_<ULID>` followed by zero or more
/// `.<kind>:<name>_<index>` segments.
pub fn execution_id(value: &str) -> bool {
    if value.len() > MAX_LEN {
        return false;
    }
    let mut parts = value.split('.');
    let Some(ulid) = parts.next().and_then(|top| top.strip_prefix("E_")) else {
        return false;
    };
    ulid_str(ulid) && parts.all(segment)
}

fn ulid_str(value: &str) -> bool {
    value.len() == 26
        // The first character carries 3 bits.
        && value.as_bytes()[0] <= b'7'
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (c.is_ascii_uppercase() && !b"ILOU".contains(&c)))
}

fn segment(value: &str) -> bool {
    let Some((join_set, index)) = value.rsplit_once('_') else {
        return false;
    };
    let Some((kind, name)) = join_set.split_once(':') else {
        return false;
    };
    matches!(kind, "o" | "n" | "g")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'/')
        && index.bytes().all(|c| c.is_ascii_digit())
        && index.parse::<u64>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::execution_id;

    #[test]
    fn accepts_top_level_and_derived_ids() {
        for valid in [
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.o:1_0",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.n:my-set/a_12.g:_3",
        ] {
            assert!(execution_id(valid), "{valid}");
        }
    }

    #[test]
    fn rejects_malformed_ids() {
        for invalid in [
            "",
            "E_",
            "01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T",
            "E_01kav3d5r8x1m8c2y6y0q8zj9t",
            "E_81KAV3D5R8X1M8C2Y6Y0Q8ZJ9T",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJIT",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.x:a_1",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.o:a",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.o:a_",
            "E_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T.o:a b_1",
            "Dly_01KAV3D5R8X1M8C2Y6Y0Q8ZJ9T",
        ] {
            assert!(!execution_id(invalid), "{invalid}");
        }
    }
}
