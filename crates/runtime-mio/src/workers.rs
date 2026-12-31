//! A worker of one listener, for the examples and the tests. Sōzu starts its own through
//! [`Server::try_new_from_config`].

use sozu_command_lib::{debug, logging::ansi_palette};

use crate::testing::*;

/// The tag of the log lines of `protocol`.
fn tag(protocol: &str) -> String {
    let (open, reset, ..) = ansi_palette();
    format!("{open}{protocol}{reset}\t >>>")
}

/// this function is not used, but is available for example and testing purposes
pub fn start_http_worker(
    config: HttpListenerConfig,
    channel: ProxyChannel,
    max_buffers: usize,
    buffer_size: usize,
) -> anyhow::Result<()> {
    let address = config.address.into();

    let ServerParts {
        event_loop,
        registry,
        sessions,
        pool,
        backends,
        client_scm_socket: _,
        server_scm_socket,
        server_config,
    } = prebuild_server(max_buffers, buffer_size, true)?;

    let token = sessions
        .borrow_mut()
        .insert_listener_slot(Protocol::HTTPListen);

    let mut proxy = HttpProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
    proxy
        .add_listener(config, token)
        .with_context(|| "Failed at creating adding the listener")?;
    proxy
        .activate_listener(&address, None)
        .with_context(|| "Failed at creating activating the listener")?;

    let mut server = Server::new(
        event_loop,
        channel,
        server_scm_socket,
        sessions,
        pool,
        backends,
        Some(proxy),
        None,
        None,
        server_config,
        None,
        false,
    )
    .with_context(|| "Failed at creating server")?;

    debug!("{} starting event loop", tag("HTTP"));
    server.run();
    debug!("{} ending event loop", tag("HTTP"));
    Ok(())
}

/// this function is not used, but is available for example and testing purposes
pub fn start_https_worker(
    config: HttpsListenerConfig,
    channel: ProxyChannel,
    max_buffers: usize,
    buffer_size: usize,
) -> anyhow::Result<()> {
    let address = config.address.into();

    let ServerParts {
        event_loop,
        registry,
        sessions,
        pool,
        backends,
        client_scm_socket: _,
        server_scm_socket,
        server_config,
    } = prebuild_server(max_buffers, buffer_size, true)?;

    let token = sessions
        .borrow_mut()
        .insert_listener_slot(Protocol::HTTPSListen);

    let mut proxy = HttpsProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
    proxy
        .add_listener(config, token)
        .with_context(|| "Failed at creating adding the listener")?;
    proxy
        .activate_listener(&address, None)
        .with_context(|| "Failed at creating activating the listener")?;

    let mut server = Server::new(
        event_loop,
        channel,
        server_scm_socket,
        sessions,
        pool,
        backends,
        None,
        Some(proxy),
        None,
        server_config,
        None,
        false,
    )
    .with_context(|| "Failed at creating server")?;

    debug!("{} starting event loop", tag("HTTPS"));
    server.run();
    debug!("{} ending event loop", tag("HTTPS"));
    Ok(())
}

/// This is not directly used by Sōzu but is available for example and testing purposes
pub fn start_tcp_worker(
    config: TcpListenerConfig,
    max_buffers: usize,
    buffer_size: usize,
    channel: ProxyChannel,
) -> anyhow::Result<()> {
    let address = config.address.into();

    let ServerParts {
        event_loop,
        registry,
        sessions,
        pool,
        backends,
        client_scm_socket: _,
        server_scm_socket,
        server_config,
    } = prebuild_server(max_buffers, buffer_size, true)?;

    let token = sessions
        .borrow_mut()
        .insert_listener_slot(Protocol::TCPListen);

    let mut proxy = TcpProxy::new(registry, sessions.clone(), pool.clone(), backends.clone());
    proxy
        .add_listener(config, token)
        .with_context(|| "Failed at creating adding the listener")?;
    proxy
        .activate_listener(&address, None)
        .with_context(|| "Failed at creating activating the listener")?;

    let mut server = Server::new(
        event_loop,
        channel,
        server_scm_socket,
        sessions,
        pool,
        backends,
        None,
        None,
        Some(proxy),
        server_config,
        None,
        false,
    )
    .with_context(|| "Failed at creating server")?;

    debug!("{} starting event loop", tag("TCP"));
    server.run();
    debug!("{} ending event loop", tag("TCP"));
    Ok(())
}
