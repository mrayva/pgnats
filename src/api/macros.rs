#[macro_export]
#[doc(hidden)]
macro_rules! impl_nats_publish {
    ($(#[$attr:meta])* $suffix:ident, $ty:ty) => {
        pastey::paste! {
            #[pgrx::pg_extern]
            $(#[$attr])*
            pub fn [<nats_publish_ $suffix>](subject: &str, payload: $ty, reply: ::pgrx::default!(Option<&str>, "NULL"), headers: ::pgrx::default!(Option<pgrx::JsonB>, "NULL")) -> anyhow::Result<()> {
                let batch_size = $crate::guc::publish_batch_size();
                if batch_size > 1 {
                    // pgnats.publish_batch_size: buffer without entering the
                    // runtime; wait only to send a full buffer or to connect.
                    return $crate::ctx::with_authorized_context(|ctx| {
                        $crate::ctx::send_buffered_at_statement_end();
                        match ctx.nats_connection.buffer_publish(subject, payload, reply, headers.map(|h| h.0), batch_size)? {
                            $crate::nats_client::Buffered::Added => Ok(()),
                            $crate::nats_client::Buffered::Full => $crate::ctx::block_on_interruptible(
                                &ctx.rt,
                                ctx.nats_connection.send_buffered(),
                            ),
                            $crate::nats_client::Buffered::NotConnected(msg) => $crate::ctx::block_on_interruptible(
                                &ctx.rt,
                                ctx.nats_connection.connect_and_buffer(msg, batch_size),
                            ),
                        }
                    });
                }
                $crate::ctx::with_authorized_context(|ctx| {
                    $crate::ctx::block_on_interruptible(&ctx.rt, async {
                        let res = ctx.nats_connection.publish(subject, payload, reply, headers.map(|h| h.0)).await;
                        tokio::task::yield_now().await;
                        res
                    })
                })
            }

            #[pgrx::pg_extern]
            #[doc = concat!("JetStream version of [`nats_publish_", stringify!($suffix), "`].")]
            pub fn [<nats_publish_ $suffix _stream>](subject: &str, payload: $ty, headers: ::pgrx::default!(Option<pgrx::JsonB>, "NULL")) -> anyhow::Result<()> {
                $crate::ctx::with_authorized_context(|ctx| {
                    $crate::ctx::block_on_interruptible(&ctx.rt, async {
                        let res = ctx.nats_connection.publish_stream(subject, payload, headers.map(|h| h.0)).await;
                        tokio::task::yield_now().await;
                        res
                    })
                })
            }
        }
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! impl_nats_request {
    ($(#[$attr:meta])* $suffix:ident, $ty:ty) => {
        pastey::paste! {
            #[pgrx::pg_extern]
            $(#[$attr])*
                pub fn [<nats_request_ $suffix>](subject: &str, payload: $ty, timeout: Option<i32>) -> anyhow::Result<Vec<u8>> {
                $crate::ctx::with_authorized_context(|ctx| {
                    // Resolve the timeout on the backend thread: reject <= 0 and
                    // clamp to `pgnats.request_timeout_max_ms` (a NULL timeout is
                    // bounded by that cap too).
                    let deadline = $crate::guc::resolve_request_timeout(timeout)?;

                    // The wait is interruptible: query cancel, statement_timeout
                    // and terminate stop it (see `ctx::block_on_interruptible`).
                    $crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.request(subject, payload, deadline))
                })
            }
        }
    };
}

#[cfg(feature = "kv")]
#[macro_export]
#[doc(hidden)]
macro_rules! impl_nats_put {
    ($(#[$attr:meta])* $suffix:ident, $ty:ty) => {
        pastey::paste! {
            #[pgrx::pg_extern]
            $(#[$attr])*
                pub fn [<nats_put_ $suffix>](bucket: String, key: &str, data: $ty) -> anyhow::Result<i64> {
                $crate::ctx::with_authorized_context(|ctx| {
                    $crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.put_value(bucket, key, data))
                    .map(|v| v.try_into().unwrap_or(i64::MAX))
                })
            }
        }
    };
}

#[cfg(feature = "kv")]
#[macro_export]
#[doc(hidden)]
macro_rules! impl_nats_get {
    ($(#[$attr:meta])* $suffix:ident, $ret:ty) => {
        pastey::paste! {
            #[pgrx::pg_extern]
            $(#[$attr])*
            pub fn [<nats_get_ $suffix>](bucket: String, key: &str) -> anyhow::Result<Option<$ret>> {
                $crate::ctx::with_authorized_context(|ctx| {
                    $crate::ctx::block_on_interruptible(&ctx.rt, ctx.nats_connection.get_value(bucket, key))
                })
            }
        }
    };
}
