//! Shared wire protocol types between `iskra-server`, `iskra-gui`, and `iskra-cli`.

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(pub u64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_comparable() {
        assert_eq!(PaneId(1), PaneId(1));
        assert_ne!(PaneId(1), PaneId(2));
        assert_eq!(SessionId(0), SessionId(0));
    }
}
