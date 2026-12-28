use std::sync::Arc;

/// What a QUIC listener serves on its connections.
#[derive(Clone, Copy)]
pub(crate) enum QuicApp {
  H3,
  Raw,
}

impl QuicApp {
  pub(crate) fn name(self) -> &'static str {
    match self {
      Self::H3 => "HTTP/3",
      Self::Raw => "QUIC",
    }
  }

  /// The `protocol` of its connection signals.
  #[cfg(feature = "signals")]
  pub(crate) fn protocol(self) -> &'static str {
    match self {
      Self::H3 => "h3",
      Self::Raw => "quic",
    }
  }
}

pub(crate) struct BoundEndpoint<E> {
  pub(crate) endpoint: E,
  pub(crate) connections: Arc<ConnectionConfig>,
}

pub(crate) struct ConnectionConfig {
  base: Arc<quinn::ServerConfig>,
  #[cfg(feature = "http3-qlog")]
  qlog: Option<super::qlog::Qlog>,
  #[cfg(feature = "http3-qlog")]
  settings: crate::ServerConfig,
  #[cfg(feature = "http3-qlog")]
  datagrams: bool,
}

impl ConnectionConfig {
  /// The QUIC config of one HTTP/3 listener, built before any worker starts so `start` reports
  /// a bad certificate or qlog directory.
  pub(crate) fn for_listener(
    tls: &rustls::ServerConfig,
    config: &crate::ServerConfig,
    #[cfg(feature = "http3-qlog")] qlog_dir: Option<&std::path::Path>,
  ) -> Result<Self, tako_rs_core::types::BoxError> {
    // Early data requires replay protection, which this server does not provide; a prebuilt
    // config may carry other ALPN ids, but this listener speaks only h3.
    let mut tls = tls.clone();
    tls.max_early_data_size = 0;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    // WebTransport advertises HTTP/3 datagrams, which RFC 9297 allows only on top of QUIC
    // datagrams (RFC 9221).
    let datagrams = config.h3_enable_datagrams || cfg!(feature = "webtransport");
    Self::build(
      tls,
      config,
      datagrams,
      #[cfg(feature = "http3-qlog")]
      qlog_dir,
    )
  }

  /// The QUIC config of one raw QUIC listener: `tls` as given, with datagrams on.
  pub(crate) fn for_raw(
    tls: &rustls::ServerConfig,
    config: &crate::ServerConfig,
    #[cfg(feature = "http3-qlog")] qlog_dir: Option<&std::path::Path>,
  ) -> Result<Self, tako_rs_core::types::BoxError> {
    Self::build(
      tls.clone(),
      config,
      true,
      #[cfg(feature = "http3-qlog")]
      qlog_dir,
    )
  }

  fn build(
    tls: rustls::ServerConfig,
    config: &crate::ServerConfig,
    datagrams: bool,
    #[cfg(feature = "http3-qlog")] qlog_dir: Option<&std::path::Path>,
  ) -> Result<Self, tako_rs_core::types::BoxError> {
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let mut base = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    base.transport_config(Arc::new(super::config::transport_config_from(
      config, datagrams,
    )));
    Ok(Self {
      base: Arc::new(base),
      #[cfg(feature = "http3-qlog")]
      qlog: qlog_dir.map(super::qlog::Qlog::new).transpose()?,
      #[cfg(feature = "http3-qlog")]
      settings: config.clone(),
      #[cfg(feature = "http3-qlog")]
      datagrams,
    })
  }

  pub(crate) fn base(&self) -> quinn::ServerConfig {
    self.base.as_ref().clone()
  }

  pub(crate) fn for_connection(&self) -> Arc<quinn::ServerConfig> {
    #[cfg(feature = "http3-qlog")]
    if let Some(qlog) = &self.qlog {
      let mut config = self.base();
      let mut transport = super::config::transport_config_from(&self.settings, self.datagrams);
      transport.qlog_stream(qlog.stream());
      config.transport_config(Arc::new(transport));
      return Arc::new(config);
    }
    self.base.clone()
  }

  /// Flushes the qlog writer once the last endpoint sharing this config is done.
  #[cfg(feature = "http3-qlog")]
  pub(crate) async fn finish(self: Arc<Self>) {
    if let Ok(config) = Arc::try_unwrap(self)
      && let Some(qlog) = config.qlog
    {
      qlog.finish().await;
    }
  }
}
