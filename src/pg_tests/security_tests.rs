#[cfg(any(test, feature = "pg_test"))]
#[pgrx::prelude::pg_schema]
mod tests {
    use pgrx::{pg_test, Spi};

    #[pg_test]
    fn test_worker_management_requires_superuser() {
        Spi::run(r#"
            CREATE ROLE pgnats_denied;
            CREATE FUNCTION public.pgnats_security_callback(bytea) RETURNS void
                LANGUAGE sql AS 'SELECT';
            SET LOCAL ROLE pgnats_denied;
            DO $$ BEGIN
                BEGIN
                    PERFORM nats_subscribe('security.test', 'public.pgnats_security_callback(bytea)'::regprocedure::oid);
                    RAISE EXCEPTION 'subscribe unexpectedly allowed';
                EXCEPTION WHEN insufficient_privilege THEN NULL; END;
                BEGIN
                    PERFORM nats_unsubscribe('security.test', 'public.pgnats_security_callback(bytea)'::regprocedure::oid);
                    RAISE EXCEPTION 'unsubscribe unexpectedly allowed';
                EXCEPTION WHEN insufficient_privilege THEN NULL; END;
                BEGIN
                    PERFORM pgnats_fdw_validator(ARRAY['host=127.0.0.1'], 'pg_foreign_server'::regclass::oid);
                    RAISE EXCEPTION 'validator unexpectedly allowed';
                EXCEPTION WHEN insufficient_privilege THEN NULL; END;
            END $$;
            RESET ROLE;
        "#).unwrap();
    }

    #[pg_test]
    fn test_server_usage_rechecked_after_role_change_and_revoke() {
        // The isolated test server has no production launcher. Disable only the
        // DDL validator for this transaction to set up its server catalog row.
        Spi::run(
            r#"
            CREATE ROLE pgnats_allowed;
            CREATE ROLE pgnats_no_usage;
            CREATE SCHEMA pgnats_shadow AUTHORIZATION pgnats_allowed;
            CREATE VIEW pgnats_shadow.pg_foreign_server AS
                SELECT * FROM pg_catalog.pg_foreign_server WHERE false;
            CREATE VIEW pgnats_shadow.pg_foreign_data_wrapper AS
                SELECT * FROM pg_catalog.pg_foreign_data_wrapper WHERE false;
            GRANT SELECT ON ALL TABLES IN SCHEMA pgnats_shadow TO pgnats_allowed;
            ALTER FOREIGN DATA WRAPPER pgnats_fdw NO VALIDATOR;
            CREATE SERVER pgnats_security_server FOREIGN DATA WRAPPER pgnats_fdw
                OPTIONS (host '127.0.0.1', port '4222');
            GRANT USAGE ON FOREIGN SERVER pgnats_security_server TO pgnats_allowed;
            SET LOCAL ROLE pgnats_allowed;
            SET LOCAL search_path = pgnats_shadow, pg_catalog, public;
            SELECT nats_publish_text('security.allowed', 'allowed');
            RESET ROLE;
            SET LOCAL ROLE pgnats_no_usage;
            DO $$ BEGIN
                BEGIN
                    PERFORM nats_publish_text('security.denied', 'denied');
                    RAISE EXCEPTION 'cached connection bypassed role check';
                EXCEPTION WHEN insufficient_privilege THEN NULL; END;
            END $$;
            RESET ROLE;
            REVOKE USAGE ON FOREIGN SERVER pgnats_security_server FROM pgnats_allowed;
            SET LOCAL ROLE pgnats_allowed;
            DO $$ BEGIN
                BEGIN
                    PERFORM nats_get_server_info();
                    RAISE EXCEPTION 'cached connection bypassed revocation';
                EXCEPTION WHEN insufficient_privilege THEN NULL; END;
            END $$;
            RESET ROLE;
        "#,
        )
        .unwrap();
    }

    #[pg_test]
    fn test_no_server_fallback_denied_to_regular_role() {
        Spi::run(
            r#"
            CREATE ROLE pgnats_no_server;
            SET LOCAL ROLE pgnats_no_server;
            DO $$ BEGIN
                BEGIN
                    PERFORM nats_get_server_info();
                    RAISE EXCEPTION 'localhost fallback unexpectedly allowed';
                EXCEPTION WHEN insufficient_privilege THEN NULL; END;
            END $$;
            RESET ROLE;
        "#,
        )
        .unwrap();
    }

    #[pg_test]
    fn test_callback_failure_undoes_only_its_own_writes() {
        use crate::bgw::subscriber::pg_api::{call_function, run_in_subtransaction};

        Spi::run(
            r#"
            CREATE TABLE public.pgnats_batch_result(value text);
            CREATE FUNCTION public.pgnats_batch_callback(b bytea) RETURNS void
                LANGUAGE plpgsql AS $$
                BEGIN
                    INSERT INTO public.pgnats_batch_result VALUES (convert_from(b, 'UTF8'));
                    IF convert_from(b, 'UTF8') LIKE 'bad%' THEN
                        RAISE EXCEPTION 'callback failed';
                    END IF;
                END $$;
        "#,
        )
        .unwrap();

        // As in a batch: several calls in one transaction, each in its own
        // subtransaction. The failed call's insert is undone, the others stay.
        for payload in ["ok1", "bad1", "ok2", "bad2", "ok3"] {
            let result = run_in_subtransaction(|| {
                call_function("public.pgnats_batch_callback", payload.as_bytes())
            });
            assert_eq!(result.is_ok(), payload.starts_with("ok"), "{payload}");
        }
        assert_eq!(
            Spi::get_one::<String>(
                "SELECT string_agg(value, ',' ORDER BY value) FROM public.pgnats_batch_result"
            )
            .unwrap(),
            Some("ok1,ok2,ok3".into())
        );

        // The saved plan follows a replaced function body.
        Spi::run(
            r#"
            CREATE OR REPLACE FUNCTION public.pgnats_batch_callback(b bytea) RETURNS void
                LANGUAGE sql AS $$ INSERT INTO public.pgnats_batch_result VALUES ('replaced') $$;
        "#,
        )
        .unwrap();
        run_in_subtransaction(|| call_function("public.pgnats_batch_callback", b"x")).unwrap();
        assert_eq!(
            Spi::get_one::<i64>(
                "SELECT count(*) FROM public.pgnats_batch_result WHERE value = 'replaced'"
            )
            .unwrap(),
            Some(1)
        );

        // A dropped function is reported as not found, so it is unregistered.
        Spi::run("DROP FUNCTION public.pgnats_batch_callback(bytea)").unwrap();
        assert!(matches!(
            run_in_subtransaction(|| call_function("public.pgnats_batch_callback", b"x")),
            Err(crate::bgw::subscriber::pg_api::CallError::NotFound)
        ));
    }

    #[pg_test]
    fn test_array_callback() {
        use std::sync::Arc;

        use crate::{
            bgw::subscriber::pg_api::{
                call_function, call_function_array, callback_takes_array, run_in_subtransaction,
            },
            utils::resolve_bytea_name,
        };

        Spi::run(
            r#"
            CREATE TABLE public.pgnats_array_result(n int, value text);
            CREATE FUNCTION public.pgnats_array_callback(b bytea[]) RETURNS void
                LANGUAGE plpgsql AS $$
                BEGIN
                    INSERT INTO public.pgnats_array_result
                        SELECT cardinality(b), convert_from(x, 'UTF8') FROM unnest(b) x;
                    IF EXISTS (SELECT FROM unnest(b) x WHERE convert_from(x, 'UTF8') = 'bad') THEN
                        RAISE EXCEPTION 'array callback failed';
                    END IF;
                END $$;
            CREATE FUNCTION public.pgnats_text_array_callback(b text[]) RETURNS void
                LANGUAGE sql AS 'SELECT';
        "#,
        )
        .unwrap();

        // bytea[] is accepted at subscribe time, text[] is not.
        let oid = |signature: &str| {
            Spi::get_one_with_args::<pgrx::pg_sys::Oid>(
                "SELECT $1::regprocedure::oid",
                &[signature.into()],
            )
            .unwrap()
            .unwrap()
        };
        assert_eq!(
            resolve_bytea_name(oid("public.pgnats_array_callback(bytea[])")).unwrap(),
            Some("public.pgnats_array_callback".into())
        );
        assert!(resolve_bytea_name(oid("public.pgnats_text_array_callback(text[])")).is_err());

        let callback = "public.pgnats_array_callback";
        assert!(run_in_subtransaction(|| callback_takes_array(callback)).unwrap());

        // Several payloads in one call, in order.
        let payloads: Vec<Arc<[u8]>> = ["a", "b", "c"]
            .iter()
            .map(|p| Arc::from(p.as_bytes()))
            .collect();
        run_in_subtransaction(|| call_function_array(callback, &payloads)).unwrap();
        // One message: a one-element array.
        run_in_subtransaction(|| call_function(callback, b"d")).unwrap();
        // A failing call undoes all of its own rows, and only those.
        let failing: Vec<Arc<[u8]>> = ["e", "bad"]
            .iter()
            .map(|p| Arc::from(p.as_bytes()))
            .collect();
        assert!(run_in_subtransaction(|| call_function_array(callback, &failing)).is_err());

        assert_eq!(
            Spi::get_one::<String>(
                "SELECT string_agg(n || ':' || value, ',' ORDER BY value) FROM public.pgnats_array_result"
            )
            .unwrap(),
            Some("3:a,3:b,3:c,1:d".into())
        );

        // A bytea callback is not an array callback, and is not called with one.
        Spi::run(
            "CREATE FUNCTION public.pgnats_one_callback(b bytea) RETURNS void LANGUAGE sql AS 'SELECT'",
        )
        .unwrap();
        assert!(
            !run_in_subtransaction(|| callback_takes_array("public.pgnats_one_callback")).unwrap()
        );
        assert!(run_in_subtransaction(|| call_function_array(
            "public.pgnats_one_callback",
            &payloads
        ))
        .is_err());
    }

    #[pg_test]
    fn test_subscription_batch_size_guc() {
        assert_eq!(
            Spi::get_one::<String>("SHOW pgnats.subscription_batch_size").unwrap(),
            Some("1".into())
        );
        assert_eq!(crate::guc::subscription_batch_size(), 1);
    }

    #[pg_test]
    fn test_callback_identity_and_owner_rechecked() {
        use crate::{bgw::subscriber::pg_api::call_function, utils::resolve_bytea_name};

        Spi::run(
            r#"
            CREATE ROLE pgnats_callback_owner;
            CREATE TABLE public.pgnats_callback_result(value text);
            CREATE FUNCTION public."PgnatsCallback"(bytea) RETURNS void LANGUAGE sql
                AS $$ INSERT INTO public.pgnats_callback_result VALUES ('quoted') $$;
            CREATE FUNCTION public.pgnatscallback(bytea) RETURNS void LANGUAGE sql
                AS $$ INSERT INTO public.pgnats_callback_result VALUES ('lowercase') $$;
        "#,
        )
        .unwrap();
        let oid = Spi::get_one::<pgrx::pg_sys::Oid>(
            "SELECT 'public.\"PgnatsCallback\"(bytea)'::regprocedure::oid",
        )
        .unwrap()
        .unwrap();
        let name = resolve_bytea_name(oid).unwrap().unwrap();
        call_function(&name, b"safe").unwrap();
        assert_eq!(
            Spi::get_one::<String>("SELECT value FROM public.pgnats_callback_result").unwrap(),
            Some("quoted".into())
        );

        Spi::run(r#"ALTER FUNCTION public."PgnatsCallback"(bytea) OWNER TO pgnats_callback_owner"#)
            .unwrap();
        assert!(resolve_bytea_name(oid).is_err());
        assert!(call_function(&name, b"safe").is_err());
        assert_eq!(
            Spi::get_one::<i64>("SELECT count(*) FROM public.pgnats_callback_result").unwrap(),
            Some(1)
        );

        Spi::run(r#"
            CREATE SCHEMA pgnats_untrusted AUTHORIZATION pgnats_callback_owner;
            CREATE FUNCTION pgnats_untrusted.callback(bytea) RETURNS void LANGUAGE sql AS 'SELECT';
            CREATE FUNCTION public.pgnats_out_only(OUT value bytea) LANGUAGE sql AS $$ SELECT ''::bytea $$;
        "#).unwrap();
        for signature in [
            "pgnats_untrusted.callback(bytea)",
            "public.pgnats_out_only()",
        ] {
            let oid = Spi::get_one_with_args::<pgrx::pg_sys::Oid>(
                "SELECT $1::regprocedure::oid",
                &[signature.into()],
            )
            .unwrap()
            .unwrap();
            assert!(resolve_bytea_name(oid).is_err());
        }
    }
}
