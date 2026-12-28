use std::sync::Arc;

use quinn_proto::ServerConfig;
use quinn_proto::TransportConfig;
use quinn_proto::VarInt;
use quinn_proto::congestion::BbrConfig;
use quinn_proto::congestion::CubicConfig;
use quinn_proto::congestion::NewRenoConfig;
use tako_rs_core::types::BoxError;

use crate::H3Congestion;

pub(crate) struct ConnectionConfig {
  base: Arc<ServerConfig>,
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
  ) -> Result<Self, BoxError> {
    // Early data requires replay protection, which this server does not provide; a prebuilt
    // config may carry other ALPN ids, but this listener speaks only h3.
    let mut tls = tls.clone();
    tls.max_early_data_size = 0;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    // WebTransport advertises HTTP/3 datagrams, which RFC 9297 allows only on top of QUIC
    // datagrams (RFC 9221).
    let datagrams = config.h3_enable_datagrams || cfg!(feature = "webtransport");
    // RFC 9114 needs three peer uni streams: control, QPACK encoder and decoder.
    let mut config = config.clone();
    config.h3_max_concurrent_uni_streams = config.h3_max_concurrent_uni_streams.max(3);
    Self::build(
      tls,
      &config,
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
  ) -> Result<Self, BoxError> {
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
  ) -> Result<Self, BoxError> {
    let crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let mut base = ServerConfig::with_crypto(Arc::new(crypto));
    base.transport_config(Arc::new(transport(config, datagrams)));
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

  /// The config an endpoint falls back to, without a qlog stream.
  pub(crate) fn endpoint(&self) -> Arc<ServerConfig> {
    Arc::clone(&self.base)
  }

  pub(crate) fn for_connection(&self) -> Arc<ServerConfig> {
    #[cfg(feature = "http3-qlog")]
    if let Some(qlog) = &self.qlog {
      let mut config = self.base.as_ref().clone();
      let mut transport = transport(&self.settings, self.datagrams);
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

/// The QUIC transport limits from the `h3_*` fields of [`crate::ServerConfig`].
fn transport(config: &crate::ServerConfig, datagrams: bool) -> TransportConfig {
  let mut tc = TransportConfig::default();
  tc.max_concurrent_bidi_streams(VarInt::from_u32(config.h3_max_concurrent_bidi_streams));
  tc.max_concurrent_uni_streams(VarInt::from_u32(config.h3_max_concurrent_uni_streams));
  tc.send_window(config.h3_send_window as u64);
  tc.receive_window(window(config.h3_receive_window));
  tc.stream_receive_window(window(config.h3_stream_receive_window));
  if let Some(idle) = config.h3_max_idle_timeout
    && let Ok(idle) = idle.try_into()
  {
    tc.max_idle_timeout(Some(idle));
  }
  tc.datagram_receive_buffer_size(datagrams.then_some(64 * 1024));
  match config.h3_congestion {
    H3Congestion::Cubic => tc.congestion_controller_factory(Arc::new(CubicConfig::default())),
    H3Congestion::NewReno => tc.congestion_controller_factory(Arc::new(NewRenoConfig::default())),
    H3Congestion::Bbr => tc.congestion_controller_factory(Arc::new(BbrConfig::default())),
  };
  tc
}

fn window(bytes: usize) -> VarInt {
  VarInt::from_u64(bytes as u64).unwrap_or(VarInt::MAX)
}
