//! The admin API knows each configured provider's prices: price overrides
//! are checked against the provider's format, and the catalog view shows
//! any provider's base prices.

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use garmr::{
    admin_api::{AdminState, build_admin_app},
    config::Secret,
    control::{ControlCache, ControlSnapshot},
    money::Micros,
    pricing::{Catalog, Catalogs, ConfiguredPrice},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::fixtures::{TOKEN, call, catalog, tenant};

/// Anthropic, OpenAI on its built-in catalog, and Ollama priced in config.
fn catalogs() -> Catalogs {
    let openai = Catalog::built_in_named("openai")
        .expect("openai catalog")
        .for_provider("openai");
    let free = ConfiguredPrice {
        input: Micros::ZERO,
        output: Micros::ZERO,
        context_window: 131_072,
        max_output: 8_192,
    };
    let ollama = Catalog::configured(
        "ollama",
        [("llama3.1:latest".to_owned(), free)],
        None,
        garmr::model_name::NameMatch::Exact,
    )
    .expect("configured prices");
    Catalogs::new([catalog(), Arc::new(openai), Arc::new(ollama)])
}

fn admin(pool: &PgPool) -> Router {
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    build_admin_app(AdminState::new(
        pool.clone(),
        &Secret::new(TOKEN),
        cache,
        catalogs(),
    ))
}

fn rates() -> Value {
    json!({
        "input": "1", "output": "2", "cache_write_5m": "1.25",
        "cache_write_1h": "2", "cache_read": "0.1",
    })
}

async fn overrides_of(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM price_overrides")
        .fetch_one(pool)
        .await
        .expect("count")
}

#[sqlx::test]
async fn rate_overrides_for_an_openai_chat_provider_are_refused(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let org = tenant(&app).await.org;
    let path = format!("/admin/v1/orgs/{org}/price-overrides");

    // Act
    let hosted = call(
        &app,
        "POST",
        &path,
        Some(json!({"provider": "openai", "model": "gpt-6-astra", "rates_usd_per_mtok": rates()})),
    )
    .await;
    let self_hosted = call(
        &app,
        "POST",
        &path,
        Some(json!({"provider": "ollama", "rates_usd_per_mtok": rates(), "discount_ppm": 10})),
    )
    .await;

    // Assert
    for reply in [&hosted, &self_hosted] {
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{reply:?}");
        assert_eq!(reply.kind(), "rates_not_supported");
        assert!(reply.message().contains("discount_ppm"), "{reply:?}");
    }
    assert_eq!(overrides_of(&pool).await, 0, "nothing written");
}

#[sqlx::test]
async fn a_discount_only_override_for_an_openai_chat_provider_is_allowed(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let org = tenant(&app).await.org;

    // Act
    let reply = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{org}/price-overrides"),
        Some(json!({"provider": "openai", "discount_ppm": 100_000})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
    assert_eq!(reply.body["provider"], "openai");
    assert_eq!(reply.body["discount_ppm"], 100_000);
    assert_eq!(reply.body["input_micros"], Value::Null);
}

#[sqlx::test]
async fn rate_overrides_for_anthropic_still_work(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let org = tenant(&app).await.org;

    // Act
    let reply = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{org}/price-overrides"),
        Some(json!({"model": "claude-sonnet-5-5", "rates_usd_per_mtok": rates()})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
    assert_eq!(reply.body["provider"], "anthropic");
    assert_eq!(reply.body["input_micros"], 1_000_000);
}

#[sqlx::test]
async fn an_override_for_a_provider_this_gateway_does_not_price_is_refused(pool: PgPool) {
    // Arrange: `vllm` is a valid slug, but not configured here.
    let app = admin(&pool);
    let org = tenant(&app).await.org;

    // Act
    let reply = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{org}/price-overrides"),
        Some(json!({"provider": "vllm", "discount_ppm": 100_000})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{reply:?}");
    assert_eq!(reply.kind(), "unknown_provider");
    assert!(!reply.message().contains("vllm"), "never echoed");
    assert_eq!(overrides_of(&pool).await, 0);
}

#[sqlx::test]
async fn the_catalog_view_shows_any_configured_provider_s_prices(pool: PgPool) {
    // Arrange
    let app = admin(&pool);

    // Act
    let anthropic = call(&app, "GET", "/admin/v1/catalog", None).await;
    let openai = call(&app, "GET", "/admin/v1/catalog?provider=openai", None).await;
    let ollama = call(&app, "GET", "/admin/v1/catalog?provider=ollama", None).await;
    let unknown = call(&app, "GET", "/admin/v1/catalog?provider=vllm", None).await;

    // Assert
    assert_eq!(anthropic.status, StatusCode::OK);
    assert_eq!(anthropic.body["provider"], "anthropic");
    assert_eq!(anthropic.body["format"], "anthropic_messages");

    assert_eq!(openai.status, StatusCode::OK, "{openai:?}");
    assert_eq!(openai.body["format"], "openai_chat");
    assert_eq!(openai.body["source"], "hosted");
    let models = openai.body["models"].as_array().expect("models");
    let astra = models
        .iter()
        .find(|model| {
            model["ids"]
                .as_array()
                .is_some_and(|ids| ids.contains(&json!("gpt-6-astra")))
        })
        .expect("gpt-6-astra listed");
    let default = &astra["tiers"]["default"];
    assert_eq!(default["chat_completions"], true);
    assert!(default["rates_micros_per_mtok"]["input"].as_i64() > Some(0));
    assert!(astra["long_context_above"].as_u64().is_some());
    assert_eq!(astra["tiers"]["ultrafast"]["chat_completions"], false);
    for (micros, usd) in [
        ("rates_micros_per_mtok", "rates_usd_per_mtok"),
        ("long_context", "long_context_usd_per_mtok"),
    ] {
        for field in ["input", "cached_input", "output"] {
            let dollars = default[usd][field].as_str().expect("decimal dollars");
            let exact = garmr::money::Micros::parse_usd(dollars)
                .expect("parses")
                .get();
            assert_eq!(
                Some(exact),
                default[micros][field].as_i64(),
                "{usd}.{field}"
            );
        }
    }

    assert_eq!(ollama.status, StatusCode::OK, "{ollama:?}");
    assert_eq!(ollama.body["source"], "configured");
    assert_eq!(ollama.body["version"], "config");
    assert_eq!(ollama.body["models"][0]["ids"], json!(["llama3.1:latest"]));
    assert_eq!(
        ollama.body["models"][0]["tiers"]["default"]["rates_micros_per_mtok"]["output"],
        0
    );
    assert_eq!(ollama.body["default_model"], Value::Null);

    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.kind(), "not_found");
}

#[sqlx::test]
async fn a_bad_catalog_query_names_its_parameter_without_echoing_it(pool: PgPool) {
    // Arrange
    let app = admin(&pool);

    // Act
    let reply = call(&app, "GET", "/admin/v1/catalog?colour=sk-secret-ish", None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
    assert_eq!(reply.kind(), "invalid_request");
    assert!(reply.message().contains("provider=<slug>"), "{reply:?}");
    assert!(!reply.message().contains("after="), "{reply:?}");
    assert!(!reply.message().contains("sk-secret-ish"), "{reply:?}");
}
