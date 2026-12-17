#![allow(clippy::expect_used, clippy::unwrap_used)]

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::prelude::pg_schema]
mod tests {
    use pgrx::pg_test;

    use crate::api;

    const NATS_HOST: &str = "127.0.0.1";
    const NATS_PORT: u16 = 4222;

    #[pg_test]
    fn test_pgnats_publish() {
        let subject = "test.test_nats_publish";
        let message = "Hello, World! 🦀".to_string();

        let res = api::nats_publish_text(subject, &message, None, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);

        let message = "Hello, World! 🦀".to_string().into_bytes();
        let res = api::nats_publish_binary(subject, &message, None, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);

        let message = pgrx::Json(serde_json::json!({"key": "value"}));
        let res = api::nats_publish_json(subject, message, None, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);

        let message = pgrx::JsonB(serde_json::json!({"key": "value"}));
        let res = api::nats_publish_jsonb(subject, message, None, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);
    }

    #[pg_test]
    fn test_pgnats_publish_flush() {
        let subject = "test.test_nats_publish_flush";

        let res = api::nats_publish_binary(subject, b"one", None, None);
        assert!(res.is_ok(), "nats_publish_binary occurs error: {:?}", res);
        let res = api::nats_publish_binary(subject, b"two", None, None);
        assert!(res.is_ok(), "nats_publish_binary occurs error: {:?}", res);

        let res = api::nats_publish_flush();
        assert!(res.is_ok(), "nats_publish_flush occurs error: {:?}", res);

        // A flush with nothing pending must also succeed, not error - the
        // common case for a caller that flushes defensively before every
        // commit regardless of whether this backend published anything.
        let res = api::nats_publish_flush();
        assert!(
            res.is_ok(),
            "nats_publish_flush on an idle connection occurs error: {:?}",
            res
        );
    }

    #[pg_test]
    fn test_pgnats_publish_stream() {
        let subject = "test.test_nats_publish_stream";
        let message = "Hello, World! 🦀".to_string();

        let res = api::nats_publish_text_stream(subject, &message, None);
        assert!(res.is_ok(), "nats_publish_stream occurs error: {:?}", res);

        let message = "Hello, World! 🦀".to_string().into_bytes();
        let res = api::nats_publish_binary_stream(subject, &message, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);

        let message = pgrx::Json(serde_json::json!({"key": "value"}));
        let res = api::nats_publish_json_stream(subject, message, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);

        let message = pgrx::JsonB(serde_json::json!({"key": "value"}));
        let res = api::nats_publish_jsonb_stream(subject, message, None);
        assert!(res.is_ok(), "nats_publish occurs error: {:?}", res);
    }

    #[pg_test]
    fn test_pgnats_publish_with_reply_and_headers() {
        use std::{
            sync::mpsc::channel,
            time::{SystemTime, UNIX_EPOCH},
        };

        use futures::StreamExt;
        use pgrx::JsonB;
        use serde_json::json;

        let unique_suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let subject = format!("test.test_nats_publish.reply_headers.{unique_suffix}");
        let reply_to = format!("test.reply.{unique_suffix}");
        let first_payload = b"payload-with-reply".to_vec();
        let second_payload = b"payload-with-headers".to_vec();
        let third_payload = b"payload-with-reply-and-headers".to_vec();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sdr, rcv) = channel();
        let subscriber_subject = subject.clone();

        let handle = rt.spawn(async move {
            let client = async_nats::connect(format!("{NATS_HOST}:{NATS_PORT}"))
                .await
                .expect("failed to connect to NATS server");

            let mut subscriber = client
                .subscribe(subscriber_subject)
                .await
                .expect("failed to subscribe");

            sdr.send(()).unwrap();

            let first = subscriber.next().await.expect("missing first message");
            let second = subscriber.next().await.expect("missing second message");
            let third = subscriber.next().await.expect("missing third message");

            (first, second, third)
        });

        rcv.recv().unwrap();

        let mut expected_headers = async_nats::HeaderMap::new();
        expected_headers.append("x-id", "123");
        expected_headers.append("x-type", "unit-test");

        let res = api::nats_publish_binary(&subject, &first_payload, Some(&reply_to), None);
        assert!(res.is_ok(), "publish with reply failed: {:?}", res);

        let headers = json!({
            "x-id": ["123"],
            "x-type": ["unit-test"]
        });
        let res = api::nats_publish_binary(
            &subject,
            &second_payload,
            None,
            Some(JsonB(headers.clone())),
        );
        assert!(res.is_ok(), "publish with headers failed: {:?}", res);

        let res = api::nats_publish_binary(
            &subject,
            &third_payload,
            Some(&reply_to),
            Some(JsonB(headers)),
        );
        assert!(
            res.is_ok(),
            "publish with reply + headers failed: {:?}",
            res
        );

        let (first, second, third) = rt.block_on(handle).unwrap();

        assert_eq!(first.reply.as_deref(), Some(reply_to.as_str()));
        assert!(first.headers.is_none());
        assert_eq!(first.payload.as_ref(), first_payload.as_slice());

        assert!(second.reply.is_none());
        assert_eq!(second.headers.as_ref(), Some(&expected_headers));
        assert_eq!(second.payload.as_ref(), second_payload.as_slice());

        assert_eq!(third.reply.as_deref(), Some(reply_to.as_str()));
        assert_eq!(third.headers.as_ref(), Some(&expected_headers));
        assert_eq!(third.payload.as_ref(), third_payload.as_slice());
    }

    #[pg_test]
    fn test_pgnats_publish_rejects_invalid_headers() {
        use pgrx::JsonB;

        let res = api::nats_publish_binary(
            "test.test_nats_publish_invalid_headers",
            b"payload",
            None,
            Some(JsonB(serde_json::json!({
                "x-id": [123]
            }))),
        );

        assert!(res.is_err(), "invalid headers should be rejected");
    }

    #[pg_test]
    fn test_pgnats_request() {
        use std::sync::mpsc::channel;

        use futures::StreamExt;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sdr, rcv) = channel();

        let handle = rt.spawn(async move {
            let client = async_nats::connect(format!("{NATS_HOST}:{NATS_PORT}"))
                .await
                .expect("failed to connect to NATS server");

            let mut subscriber = client
                .subscribe("test.test_nats_request".to_string())
                .await
                .expect("failed to subscribe");

            sdr.send(()).unwrap();

            while let Some(message) = subscriber.next().await {
                if let Some(reply) = message.reply {
                    client
                        .publish(reply, message.payload)
                        .await
                        .expect("failed to send reply");
                }
            }
        });

        rcv.recv().unwrap();

        let request_text = "Test request".to_string();
        let res = api::nats_request_text("test.test_nats_request", request_text.clone(), None);
        assert!(res.is_ok(), "nats_request_text failed: {:?}", res);
        assert_eq!(res.unwrap().as_slice(), request_text.as_bytes());

        let request_binary = b"Binary request".to_vec();
        let res = api::nats_request_binary("test.test_nats_request", request_binary.clone(), None);
        assert!(res.is_ok(), "nats_request_binary failed: {:?}", res);
        assert_eq!(res.unwrap(), request_binary);

        let request_json = pgrx::Json(serde_json::json!({"action": "ping"}));
        let res = api::nats_request_json("test.test_nats_request", request_json, None);
        assert!(res.is_ok(), "nats_request_json failed: {:?}", res);

        let request_jsonb = pgrx::JsonB(serde_json::json!({"action": "ping"}));
        let res = api::nats_request_jsonb("test.test_nats_request", request_jsonb, None);
        assert!(res.is_ok(), "nats_request_jsonb failed: {:?}", res);

        handle.abort();
    }

    #[cfg(feature = "kv")]
    #[pg_test]
    fn test_pgnats_put_and_get_binary() {
        let bucket = "test_default".to_string();
        let key = "binary_key";
        let data = b"binary data";

        let put_res = api::nats_put_binary(bucket.clone(), key, data.to_vec());
        assert!(
            put_res.is_ok(),
            "nats_put_binary occurs error: {:?}",
            put_res
        );

        let get_res = api::nats_get_binary(bucket.clone(), key);
        assert!(
            get_res.is_ok(),
            "nats_get_binary occurs error: {:?}",
            get_res
        );

        let value = get_res.unwrap();
        assert_eq!(data.as_slice(), value.unwrap());
    }

    #[cfg(feature = "kv")]
    #[pg_test]
    fn test_pgnats_put_and_get_text() {
        let bucket = "test_default".to_string();
        let key = "text_key";
        let text = "Hello, text!";

        let put_res = api::nats_put_text(bucket.clone(), key, text);
        assert!(put_res.is_ok(), "nats_put_text occurs error: {:?}", put_res);

        let get_res = api::nats_get_text(bucket.clone(), key);
        assert!(get_res.is_ok(), "nats_get_text occurs error {:?}", get_res);

        let value = get_res.unwrap();
        assert_eq!(text, value.unwrap());
    }

    #[cfg(feature = "kv")]
    #[pg_test]
    fn test_pgnats_put_and_get_json() {
        let bucket = "test_default".to_string();
        let key = "json_key";
        let json_value = serde_json::json!({"key": "value"});
        let json_input = pgrx::Json(json_value.clone());

        let put_res = api::nats_put_json(bucket.clone(), key, json_input);
        assert!(put_res.is_ok(), "nats_put_json occurs error: {:?}", put_res);

        let get_res = api::nats_get_json(bucket.clone(), key);
        assert!(get_res.is_ok(), "nats_get_json occurs error: {:?}", get_res);

        let returned_json = get_res.unwrap();
        assert_eq!(json_value, returned_json.map(|v| v.0).unwrap());
    }

    #[cfg(feature = "kv")]
    #[pg_test]
    fn test_pgnats_put_and_get_jsonb() {
        let bucket = "test_default".to_string();
        let key = "jsonb_key";
        let json_value = serde_json::json!({"key": "value"});
        let jsonb_input = pgrx::JsonB(json_value.clone());

        let put_res = api::nats_put_jsonb(bucket.clone(), key, jsonb_input);
        assert!(
            put_res.is_ok(),
            "nats_put_jsonb occurs error: {:?}",
            put_res
        );

        let get_res = api::nats_get_jsonb(bucket.clone(), key);
        assert!(
            get_res.is_ok(),
            "nats_get_jsonb occurs error: {:?}",
            get_res
        );

        let returned_json = get_res.unwrap();
        assert_eq!(json_value, returned_json.map(|v| v.0).unwrap());
    }

    #[cfg(feature = "kv")]
    #[pg_test]
    fn test_pgnats_delete_value() {
        let bucket = "test_default".to_string();
        let key = "delete_key";
        let text = "to be deleted";

        let put_res = api::nats_put_text(bucket.clone(), key, text);
        assert!(put_res.is_ok(), "nats_put_text occurs error: {:?}", put_res);

        let del_res = api::nats_delete_value(bucket.clone(), key);
        assert!(
            del_res.is_ok(),
            "nats_delete_value occurs error: {:?}",
            del_res
        );

        let get_res = api::nats_get_text(bucket.clone(), key);
        assert!(get_res.is_ok(), "nats_get_text occurs error: {:?}", get_res);

        let value = get_res.unwrap();
        assert_eq!(None, value);
    }

    #[cfg(feature = "object_store")]
    #[pg_test]
    fn test_pgnats_put_and_get_file() {
        let bucket = "test_file_io".to_string();
        let key = "test_file.txt";
        let content = b"file content for testing".to_vec();

        let put_res = api::nats_put_file(bucket.clone(), key, content.clone());
        assert!(put_res.is_ok(), "put_file failed: {:?}", put_res);

        let get_res = api::nats_get_file(bucket.clone(), key);
        assert!(get_res.is_ok(), "get_file failed: {:?}", get_res);

        let returned = get_res.unwrap();
        assert_eq!(content, returned);

        api::pgnats_reload_conf_force();
        assert_eq!(content, api::nats_get_file(bucket, key).unwrap());
    }

    #[cfg(feature = "object_store")]
    #[pg_test]
    fn test_pgnats_file_info() {
        let bucket = "test_file_info".to_string();
        let key = "info.txt";
        let content = b"12345".to_vec();

        api::nats_put_file(bucket.clone(), key, content.clone()).unwrap();

        let info_res = api::nats_get_file_info(bucket.clone(), key);
        assert!(info_res.is_ok(), "get_file_info failed",);

        let mut info = info_res.unwrap();
        let info = info.next().unwrap();
        assert_eq!(info.0, key);
        assert_eq!(info.7 as usize, content.len());
    }

    #[cfg(feature = "object_store")]
    #[pg_test]
    fn test_pgnats_file_list() {
        let bucket = "test_file_list".to_string();
        let files = vec![
            ("list1.txt", b"one".to_vec()),
            ("list2.txt", b"two".to_vec()),
        ];

        for (key, content) in &files {
            api::nats_put_file(bucket.clone(), key, content.clone()).unwrap();
        }

        let list_res = api::nats_get_file_list(bucket.clone());
        assert!(list_res.is_ok(), "get_file_list failed");

        let list = list_res.unwrap();
        let file_names: Vec<String> = list.into_iter().map(|info| info.0).collect();

        for (key, _) in files {
            assert!(file_names.contains(&key.to_string()));
        }
    }

    #[cfg(feature = "object_store")]
    #[pg_test]
    fn test_pgnats_delete_file() {
        let bucket = "test_file_delete".to_string();
        let key = "delete_me.txt";
        let content = b"goodbye".to_vec();

        api::nats_put_file(bucket.clone(), key, content).unwrap();
        api::nats_delete_file(bucket.clone(), key).unwrap();

        let get_res = api::nats_get_file(bucket.clone(), key);
        assert!(
            get_res.is_err(),
            "get_file after delete failed: {:?}",
            get_res
        );
    }

    /// A subscriber on its own runtime that forwards each payload (as text)
    /// to the returned channel. Returns once the subscription is active.
    fn buffered_test_subscriber(
        subject: &str,
    ) -> (tokio::runtime::Runtime, std::sync::mpsc::Receiver<String>) {
        use futures::StreamExt;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (msg_tx, msg_rx) = std::sync::mpsc::channel();
        let subject = subject.to_string();
        rt.spawn(async move {
            let client = async_nats::connect(format!("{NATS_HOST}:{NATS_PORT}"))
                .await
                .expect("failed to connect to NATS server");
            let mut sub = client
                .subscribe(subject)
                .await
                .expect("failed to subscribe");
            client.flush().await.expect("failed to flush subscription");
            ready_tx.send(()).unwrap();
            while let Some(msg) = sub.next().await {
                if msg_tx
                    .send(String::from_utf8_lossy(&msg.payload).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        });
        ready_rx.recv().unwrap();
        (rt, msg_rx)
    }

    /// Collects messages until `n` have arrived (panicking after 5 s), then
    /// waits `quiet` more and checks that no others arrive.
    fn receive_exactly(
        rx: &std::sync::mpsc::Receiver<String>,
        n: usize,
        quiet: std::time::Duration,
    ) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got = Vec::new();
        while got.len() < n {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(left) {
                Ok(m) => got.push(m),
                Err(_) => break,
            }
        }
        assert_eq!(
            got.len(),
            n,
            "received {} of {n} messages: {got:?}",
            got.len()
        );
        let extra = rx.recv_timeout(quiet);
        assert!(
            extra.is_err(),
            "received more than {n} messages: {got:?} then {extra:?}"
        );
        got
    }

    fn unique_subject(name: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("test.{name}.{nanos}")
    }

    fn texts(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|i| format!("m{i}")).collect()
    }

    #[pg_test]
    fn test_pgnats_publish_batch_size_sends_full_batches_then_rest_on_flush() {
        let subject = unique_subject("publish_batch_size");
        let (_rt, rx) = buffered_test_subscriber(&subject);

        pgrx::Spi::run("SET pgnats.publish_batch_size = 4").unwrap();
        for m in texts(0..10) {
            api::nats_publish_text(&subject, &m, None, None).unwrap();
        }

        // Two full batches go out; the last two messages wait in the buffer.
        let quiet = std::time::Duration::from_millis(300);
        assert_eq!(receive_exactly(&rx, 8, quiet), texts(0..8));

        api::nats_publish_flush().unwrap();
        assert_eq!(receive_exactly(&rx, 2, quiet), texts(8..10));
    }

    #[pg_test]
    fn test_pgnats_publish_batch_size_keeps_order_with_unbuffered_publish() {
        let subject = unique_subject("publish_batch_size_order");
        let (_rt, rx) = buffered_test_subscriber(&subject);

        pgrx::Spi::run("SET pgnats.publish_batch_size = 100").unwrap();
        for m in texts(0..3) {
            api::nats_publish_text(&subject, &m, None, None).unwrap();
        }
        // Back to unbuffered: this publish sends the three buffered ones first.
        pgrx::Spi::run("SET pgnats.publish_batch_size = 1").unwrap();
        api::nats_publish_text(&subject, "m3", None, None).unwrap();

        let quiet = std::time::Duration::from_millis(300);
        assert_eq!(receive_exactly(&rx, 4, quiet), texts(0..4));
    }

    #[pg_test]
    fn test_pgnats_publish_batch_size_payloads_intact_across_buffer_chunks() {
        use futures::StreamExt;

        // Payloads from empty to larger than the 64 KiB shared buffer chunk,
        // enough of them to fill several chunks: each must arrive intact, in
        // order, under its own subject.
        let subject = unique_subject("publish_batch_size_chunks");
        let sizes: Vec<usize> = (0..300)
            .map(|i| match i % 7 {
                0 => 0,
                1 => 100 * 1024,
                2 => 64 * 1024,
                _ => (i * 37) % 3000,
            })
            .collect();
        let payload = |i: usize, len: usize| -> Vec<u8> {
            (0..len).map(|j| ((i * 31 + j) % 251) as u8).collect()
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let wildcard = format!("{subject}.*");
        let count = sizes.len();
        let handle = rt.spawn(async move {
            let client = async_nats::connect(format!("{NATS_HOST}:{NATS_PORT}"))
                .await
                .expect("failed to connect to NATS server");
            let mut sub = client
                .subscribe(wildcard)
                .await
                .expect("failed to subscribe");
            client.flush().await.expect("failed to flush subscription");
            ready_tx.send(()).unwrap();
            let mut got = Vec::new();
            while got.len() < count {
                let msg = tokio::time::timeout(std::time::Duration::from_secs(10), sub.next())
                    .await
                    .expect("timed out waiting for messages")
                    .expect("subscription ended");
                got.push((msg.subject.to_string(), msg.payload.to_vec()));
            }
            got
        });
        ready_rx.recv().unwrap();

        pgrx::Spi::run("SET pgnats.publish_batch_size = 8").unwrap();
        for (i, &len) in sizes.iter().enumerate() {
            api::nats_publish_binary(&format!("{subject}.{i}"), &payload(i, len), None, None)
                .unwrap();
        }
        api::nats_publish_flush().unwrap();

        let got = rt.block_on(handle).unwrap();
        for (i, (got_subject, got_payload)) in got.iter().enumerate() {
            assert_eq!(got_subject, &format!("{subject}.{i}"));
            assert!(
                got_payload == &payload(i, sizes[i]),
                "payload {i} ({} bytes) differs",
                sizes[i]
            );
        }
    }

    #[pg_test]
    fn test_pgnats_publish_batch_size_rejects_bad_rows_at_once() {
        let subject = unique_subject("publish_batch_size_checks");
        let (_rt, rx) = buffered_test_subscriber(&subject);

        pgrx::Spi::run("SET pgnats.publish_batch_size = 100").unwrap();

        let res = api::nats_publish_text("bad subject", "x", None, None);
        assert!(res.is_err(), "subject with a space was buffered: {res:?}");
        let res = api::nats_publish_text(&subject, "x", Some("bad reply"), None);
        assert!(res.is_err(), "reply with a space was buffered: {res:?}");
        let res = api::nats_publish_binary(&subject, &vec![0u8; 64 * 1024 * 1024], None, None);
        assert!(
            res.is_err(),
            "payload over max_payload was buffered: {res:?}"
        );
        let headers = pgrx::JsonB(serde_json::json!({ "x-id": 1 }));
        let res = api::nats_publish_text(&subject, "x", None, Some(headers));
        assert!(res.is_err(), "non-string header was buffered: {res:?}");

        // The rejected rows left nothing behind; a good one still goes through.
        api::nats_publish_text(&subject, "ok", None, None).unwrap();
        api::nats_publish_flush().unwrap();
        let quiet = std::time::Duration::from_millis(300);
        assert_eq!(receive_exactly(&rx, 1, quiet), vec!["ok".to_string()]);
    }

    #[pg_test]
    fn test_pgnats_publish_batch_size_sends_at_statement_end() {
        let subject = unique_subject("publish_batch_size_statement_end");
        let (_rt, rx) = buffered_test_subscriber(&subject);

        pgrx::Spi::run("SET pgnats.publish_batch_size = 100").unwrap();

        // A cursor runs its query in its own portal; closing the cursor drops
        // that portal's memory context, as the end of a statement does, which
        // must send the buffer without any later pgnats call.
        let query = format!(
            "SELECT nats_publish_text('{subject}', 'm' || (g - 1)) FROM generate_series(1, 5) g"
        );
        pgrx::Spi::connect(|client| {
            let mut cursor = client.open_cursor(query.as_str(), &[]);
            let rows = cursor.fetch(100).unwrap();
            assert_eq!(rows.len(), 5);
        });

        let quiet = std::time::Duration::from_millis(300);
        assert_eq!(receive_exactly(&rx, 5, quiet), texts(0..5));
    }
}
