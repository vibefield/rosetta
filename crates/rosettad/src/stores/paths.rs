//! Store names.

/// The one store of a format-1 record, at today's paths.
pub(crate) const HOME: &str = "_home";
/// What an index kept at today's paths leaves once it became stores.
pub(crate) const LEGACY: &str = "_legacy";

/// The grammar of a store name the enrollment record may hold:
/// `^[a-z0-9][a-z0-9-]{0,62}$`. Names beginning `_` are rosetta's own.
pub(crate) fn is_store_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}
