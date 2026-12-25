//! The SETTINGS of one side of a connection (RFC 9113 §6.5.2, RFC 8441,
//! RFC 9218).

/// RFC 9113 §6.5.2: the initial `SETTINGS_HEADER_TABLE_SIZE`.
pub const DEFAULT_HEADER_TABLE_SIZE: u32 = 4096;
/// RFC 9113 sets no initial `SETTINGS_MAX_CONCURRENT_STREAMS`, and recommends
/// at least this one.
pub const DEFAULT_MAX_CONCURRENT_STREAMS: u32 = 100;
/// RFC 9113 §6.5.2: the initial `SETTINGS_INITIAL_WINDOW_SIZE`, 65 535 bytes.
pub const DEFAULT_INITIAL_WINDOW_SIZE: u32 = (1 << 16) - 1;
/// RFC 9113 §6.5.2: the initial `SETTINGS_MAX_FRAME_SIZE`, 16 384 bytes, also
/// the lowest one.
pub const DEFAULT_MAX_FRAME_SIZE: u32 = 1 << 14;
/// RFC 9113 sets no initial `SETTINGS_MAX_HEADER_LIST_SIZE`: this one, 64 KiB,
/// is the default of [`H2Settings`].
pub const MAX_HEADER_LIST_SIZE: usize = 65536;
/// RFC 9113 §6.5.2: what each field adds to the header list size, beside the
/// uncompressed length of its name and of its value. It is what bounds the
/// number of fields under a budget in bytes: without it, a peer could send
/// about 33 times more of them.
pub const HEADER_FIELD_SIZE_OVERHEAD: usize = 32;

/// The value of each setting, as [`serializer::gen_settings`] announces them.
///
/// The default is what an intermediary announces: RFC 9113's initial values,
/// no server push, a bounded number of streams and a bounded header list.
///
/// [`serializer::gen_settings`]: super::serializer::gen_settings
#[derive(Debug, Clone, Copy)]
pub struct H2Settings {
    pub settings_header_table_size: u32,
    pub settings_enable_push: bool,
    pub settings_max_concurrent_streams: u32,
    pub settings_initial_window_size: u32,
    pub settings_max_frame_size: u32,
    pub settings_max_header_list_size: u32,
    /// RFC 8441
    pub settings_enable_connect_protocol: bool,
    /// RFC 9218
    pub settings_no_rfc7540_priorities: bool,
}

impl Default for H2Settings {
    fn default() -> Self {
        Self {
            settings_header_table_size: DEFAULT_HEADER_TABLE_SIZE,
            settings_enable_push: false,
            settings_max_concurrent_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
            settings_initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
            settings_max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            settings_max_header_list_size: MAX_HEADER_LIST_SIZE as u32,
            settings_enable_connect_protocol: false,
            settings_no_rfc7540_priorities: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An intermediary neither pushes nor accepts a push, does not offer the
    /// extended CONNECT of RFC 8441, and tells its peer that it ignores the
    /// priorities of RFC 7540.
    #[test]
    fn an_intermediary_offers_no_more_than_it_does() {
        let settings = H2Settings::default();
        assert!(!settings.settings_enable_push);
        assert!(!settings.settings_enable_connect_protocol);
        assert!(settings.settings_no_rfc7540_priorities);
    }

    /// The initial values of RFC 9113 §6.5.2.
    #[test]
    fn the_initial_values_are_those_of_the_rfc() {
        assert_eq!(DEFAULT_HEADER_TABLE_SIZE, 4_096);
        assert_eq!(DEFAULT_INITIAL_WINDOW_SIZE, 65_535);
        assert_eq!(DEFAULT_MAX_FRAME_SIZE, 16_384);
    }
}
