use std::time::Duration;

pub mod aggregator;
pub mod async_backend;
pub mod chunked_flush_h1_backend;
pub mod client;
pub mod h2_backend;
pub mod https_client;
pub mod raw_h2_response_backend;
pub mod raw_h2_stall_backend;
pub mod single_read_h1_backend;
pub mod sync_backend;
pub mod tls_backend;
pub mod udp_backend;
pub mod udp_client;

/// How long the blocking mocks (`client::Client`, `sync_backend::Backend`)
/// wait for one event: a connection, the next bytes, room to write.
///
/// An event returns at once, so this only sets how late the proxy may be, and
/// how long a test that expects nothing watches for it. It is not a bound on
/// the latency of the proxy: a test that needs one measures it. All the tests
/// share one process with their workers, where a thread can wait for more than
/// a tenth of a second, the former value, before it runs.
pub(crate) const EVENT_BUDGET: Duration = Duration::from_secs(1);
