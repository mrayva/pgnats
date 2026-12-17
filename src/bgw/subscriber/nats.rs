use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    sync::Arc,
};

use futures::Stream;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;

use crate::{
    bgw::subscriber::{
        channel::{WorkerChannels, WorkerMetrics},
        pg_api::CallError,
        InternalWorkerMessage,
    },
    config::{NatsConnectionOptions, NatsTlsOptions},
    utils::resolve_config_path,
    warn,
};

pub(crate) struct NatsSubscription {
    handler: JoinHandle<()>,
    funcs: HashSet<Arc<str>>,
}

pub(crate) struct NatsConnectionState {
    client: async_nats::Client,
    subscriptions: HashMap<Arc<str>, NatsSubscription>,
}

impl NatsConnectionState {
    pub(super) async fn new(
        config: &NatsConnectionOptions,
        metrics: Arc<WorkerMetrics>,
    ) -> anyhow::Result<Self> {
        let client = Self::connect_nats(config, metrics).await?;
        Ok(Self {
            client,
            subscriptions: HashMap::new(),
        })
    }

    pub(super) fn subscribe(
        &mut self,
        subject: Arc<str>,
        fn_name: Arc<str>,
        rt: &tokio::runtime::Runtime,
        channels: WorkerChannels,
    ) {
        match self.subscriptions.entry(subject.clone()) {
            // Subject already exists; update or add the function handler
            Entry::Occupied(mut s) => {
                let _ = s.get_mut().funcs.insert(fn_name);
            }
            // First time subscribing to this subject
            Entry::Vacant(se) => {
                // Spawn a new handler task for the function
                let handler = Self::spawn_subscription_task(
                    self.client.clone(),
                    rt,
                    channels,
                    subject.clone(),
                );

                let _ = se.insert(NatsSubscription {
                    handler,
                    funcs: HashSet::from([fn_name]),
                });
            }
        }
    }

    pub(super) fn unsubscribe(&mut self, subject: Arc<str>, fn_name: Arc<str>) {
        if let Entry::Occupied(mut e) = self.subscriptions.entry(subject.clone()) {
            let _ = e.get_mut().funcs.remove(&fn_name);

            if e.get().funcs.is_empty() {
                let sub = e.remove();
                sub.handler.abort();
            }
        }
    }

    pub(super) fn unsubscribe_subject(&mut self, subject: &str) {
        if let Some(sub) = self.subscriptions.remove(subject) {
            sub.handler.abort();
        }
    }

    pub(super) fn unsubscribe_all(&mut self) -> HashMap<Arc<str>, NatsSubscription> {
        let subs = std::mem::take(&mut self.subscriptions);
        for sub in subs.values() {
            sub.handler.abort();
        }

        subs
    }

    pub(super) fn run_callbacks(
        &mut self,
        subject: &str,
        db_name: &str,
        data: Arc<[u8]>,
        callback: impl Fn(&str, &[u8]) -> Result<(), CallError>,
    ) {
        if let Some(subject) = self.subscriptions.get_mut(subject) {
            subject.funcs.retain(|fnname| {
                if let Err(err) = callback(fnname, &data) {
                    match err {
                        CallError::NotFound => {
                            warn!(
                                context = db_name,
                                "Function '{fnname}' was dropped, unregistering...",
                            );
                            false
                        }
                        CallError::Other(err) => {
                            warn!(
                                context = db_name,
                                "Error while calling subscriber function '{fnname}': {err:?}",
                            );
                            true
                        }
                    }
                } else {
                    true
                }
            });
        }
    }

    /// Like `run_callbacks`, for several payloads of one subject: `callback`
    /// gets each function name with all the payloads, in arrival order.
    pub(super) fn run_callbacks_batch(
        &mut self,
        subject: &str,
        db_name: &str,
        payloads: &[Arc<[u8]>],
        callback: impl Fn(&str, &[Arc<[u8]>]) -> Result<(), CallError>,
    ) {
        if let Some(subject) = self.subscriptions.get_mut(subject) {
            subject
                .funcs
                .retain(|fnname| match callback(fnname, payloads) {
                    Ok(()) => true,
                    Err(CallError::NotFound) => {
                        warn!(
                            context = db_name,
                            "Function '{fnname}' was dropped, unregistering...",
                        );
                        false
                    }
                    Err(CallError::Other(err)) => {
                        warn!(
                            context = db_name,
                            "Error while calling subscriber function '{fnname}': {err:?}",
                        );
                        true
                    }
                });
        }
    }

    pub(super) fn reconnect_nats(
        &mut self,
        config: &NatsConnectionOptions,
        rt: &tokio::runtime::Runtime,
        channels: WorkerChannels,
    ) -> anyhow::Result<()> {
        let client = rt.block_on(Self::connect_nats(config, channels.metrics().clone()))?;

        let mut subs = self.unsubscribe_all();

        for (subject, sub) in &mut subs {
            sub.handler = Self::spawn_subscription_task(
                client.clone(),
                rt,
                channels.clone(),
                subject.clone(),
            );
        }

        self.client = client;
        self.subscriptions = subs;

        Ok(())
    }

    pub(super) async fn publish(&self, subject: String, body: Vec<u8>) -> anyhow::Result<()> {
        self.client.publish(subject, body.into()).await?;
        self.client.flush().await?;

        Ok(())
    }
    pub(super) async fn drain(&self) -> anyhow::Result<()> {
        self.client.drain().await?;

        Ok(())
    }

    async fn connect_nats(
        config: &NatsConnectionOptions,
        metrics: Arc<WorkerMetrics>,
    ) -> anyhow::Result<async_nats::Client> {
        let mut opts = async_nats::ConnectOptions::new()
            .client_capacity(config.capacity)
            .event_callback(move |event| {
                let metrics = metrics.clone();
                async move {
                    // A full subscription buffer: async-nats dropped a message.
                    if let async_nats::Event::SlowConsumer(_) = event {
                        metrics.record_drop();
                    }
                }
            });

        if let Some(tls) = &config.tls {
            match tls {
                NatsTlsOptions::Tls { ca } => {
                    opts = opts
                        .require_tls(true)
                        .add_root_certificates(resolve_config_path(ca)?);
                }
                NatsTlsOptions::MutualTls { ca, cert, key } => {
                    opts = opts
                        .require_tls(true)
                        .add_root_certificates(resolve_config_path(ca)?)
                        .add_client_certificate(
                            resolve_config_path(cert)?,
                            resolve_config_path(key)?,
                        );
                }
            }
        }

        Ok(opts
            .connect(format!("{}:{}", config.host, config.port))
            .await?)
    }

    fn spawn_subscription_task(
        client: async_nats::Client,
        rt: &tokio::runtime::Runtime,
        channels: WorkerChannels,
        subject: Arc<str>,
    ) -> JoinHandle<()> {
        rt.spawn(async move {
            match client.subscribe(subject.to_string()).await {
                Ok(mut sub) => {
                    Self::forward_subscription_stream(&mut sub, &channels, subject).await;
                }
                Err(err) => {
                    // A subscribe failure is a control message: reliable, not
                    // subject to the bounded callback lane.
                    channels.send_control(InternalWorkerMessage::UnsubscribeSubject {
                        subject: subject.clone(),
                        reason: err.to_string(),
                    });
                }
            }
        })
    }

    async fn forward_subscription_stream<S>(
        sub: &mut S,
        channels: &WorkerChannels,
        subject: Arc<str>,
    ) where
        S: Stream<Item = async_nats::Message> + Unpin,
    {
        while let Some(msg) = sub.next().await {
            // At-most-once beyond the byte budget: queue it, or drop and
            // count it; never block the task.
            let _ = channels.try_send_callback(InternalWorkerMessage::CallbackCall {
                subject: subject.clone(),
                data: Arc::from(msg.payload.to_vec()),
            });
        }

        // The stream ended (server closed it, or the connection dropped for
        // good): tell the worker over the reliable control lane, so the
        // subscription is not left silently dead.
        channels.send_control(InternalWorkerMessage::UnsubscribeSubject {
            subject,
            reason: "subscription stream ended".to_string(),
        });
    }
}

impl Drop for NatsConnectionState {
    fn drop(&mut self) {
        let _ = self.unsubscribe_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::NatsConnectionState;
    use crate::bgw::subscriber::{channel::WorkerChannels, message::InternalWorkerMessage};

    fn build_message(subject: &str, payload: &[u8]) -> async_nats::Message {
        async_nats::Message {
            subject: subject.into(),
            reply: None,
            payload: payload.to_vec().into(),
            headers: None,
            status: None,
            description: None,
            length: payload.len(),
        }
    }

    #[test]
    fn test_subscription_stream_end_is_reported() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to initialize tokio runtime");
        let (channels, mut receivers) = WorkerChannels::new(1 << 20).unwrap();
        let subject: Arc<str> = Arc::from("subject.test");
        let mut stream = tokio_stream::iter(vec![
            build_message("subject.test", b"one"),
            build_message("subject.test", b"two"),
        ]);

        rt.block_on(NatsConnectionState::forward_subscription_stream(
            &mut stream,
            &channels,
            subject.clone(),
        ));

        // Payloads go on the callback lane, in order.
        for expected in [b"one", b"two"] {
            assert!(matches!(
                receivers.callback.try_recv(),
                Ok(InternalWorkerMessage::CallbackCall { subject: s, data })
                    if s.as_ref() == subject.as_ref() && data.as_ref() == expected
            ));
        }
        assert!(receivers.callback.try_recv().is_err());

        // The end of the stream goes on the reliable control lane.
        assert!(matches!(
            receivers.control.try_recv(),
            Ok(InternalWorkerMessage::UnsubscribeSubject { subject: s, reason })
                if s.as_ref() == subject.as_ref() && reason == "subscription stream ended"
        ));
    }
}
