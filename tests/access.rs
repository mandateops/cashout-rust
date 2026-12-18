//! Tenant isolation and role checks on every route that reads or moves money.

mod common;

use common::{
    Harness, OPERATOR, OTHER_TENANT, OWNER, TENANT, operator, text, user, user_in, viewer,
};
use reqwest::StatusCode;
use serde_json::json;

#[tokio::test]
async fn tenants_and_roles_are_enforced() {
    let harness = Harness::start().await;
    harness.fund(OWNER, 10_000).await;
    let payee = harness.payee().await;
    let (_, body) = harness.pay(&payee, "payout-isolation", 1_000).await;
    let reference = text(&body, "providerReference");
    let cashout = text(&body, "cashoutId");
    let history = format!("/v1/cashouts/by-reference/{reference}/history");

    assert_eq!(
        harness.get(&viewer(TENANT), &history).await.0,
        StatusCode::OK
    );
    assert_eq!(
        harness.get(&viewer(OTHER_TENANT), &history).await.0,
        StatusCode::NOT_FOUND,
        "other tenants see nothing"
    );
    assert_eq!(
        harness.get(&user(OWNER), &history).await.0,
        StatusCode::FORBIDDEN,
        "owners do not read audit history"
    );
    assert_eq!(
        harness
            .get(&user(OWNER), &format!("/v1/cashouts/{cashout}"))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        harness
            .get(&user("user-2"), &format!("/v1/cashouts/{cashout}"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness
            .get(
                &user_in(OWNER, OTHER_TENANT),
                &format!("/v1/cashouts/{cashout}")
            )
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness.get("not-a-token", "/v1/wallet").await.0,
        StatusCode::UNAUTHORIZED
    );

    let (status, _) = harness.pay(&payee, "payout-by-viewer", 1).await;
    assert_eq!(status, StatusCode::CREATED, "baseline: the owner may pay");
    let (status, _) = harness
        .post(&viewer(TENANT), "/v1/payouts", json!({"clientReference": "viewer-payout", "payeeId": payee, "currency": "ZAR", "amountMinor": "1"}))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers move no money");
    let (status, _) = harness
        .post(&user(OWNER), "/v1/deposits", json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "1", "reference": "self-deposit"}))
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "owners cannot credit themselves"
    );
    let (status, _) = harness
        .post(&user_in("user-9", OTHER_TENANT), "/v1/payouts", json!({"clientReference": "cross-tenant", "payeeId": payee, "currency": "ZAR", "amountMinor": "1"}))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another tenant's payee is invisible"
    );
}

#[tokio::test]
async fn deposits_are_recorded_once_per_reference() {
    let harness = Harness::start().await;
    let deposit = json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "500", "reference": "bank-line-0001"});
    assert_eq!(
        harness
            .post(&operator(), "/v1/deposits", deposit.clone())
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        harness.post(&operator(), "/v1/deposits", deposit).await.0,
        StatusCode::OK
    );
    let changed = json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "501", "reference": "bank-line-0001"});
    assert_eq!(
        harness.post(&operator(), "/v1/deposits", changed).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(harness.balance().await, 500);
}

#[tokio::test]
async fn malformed_bodies_are_refused() {
    let harness = Harness::start().await;
    for body in [
        json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "1.5", "reference": "bank-line-0002"}),
        json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "-1", "reference": "bank-line-0002"}),
        json!({"owner": OWNER, "currency": "USD", "amountMinor": "1", "reference": "bank-line-0002"}),
        json!({"owner": OWNER, "currency": "ZAR", "amountMinor": 1, "reference": "bank-line-0002"}),
        json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "1", "reference": "bank-line-0002", "extra": true}),
        json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "0", "reference": "bank-line-0002"}),
    ] {
        let (status, reply) = harness
            .post(&operator(), "/v1/deposits", body.clone())
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {reply}");
    }
}

#[tokio::test]
async fn operators_cannot_fund_their_own_wallet() {
    let harness = Harness::start().await;
    let (status, body) = harness
        .post(
            &operator(),
            "/v1/deposits",
            json!({"owner": OPERATOR, "currency": "ZAR", "amountMinor": "500", "reference": "self-funding-01"}),
        )
        .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("own_wallet"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_deposits_under_one_reference_post_once_and_replay() {
    let harness = Harness::start().await;
    let deposit = json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "500", "reference": "bank-line-race1"});
    let token = operator();
    let replies = futures::future::join_all(
        (0..8).map(|_| harness.post(&token, "/v1/deposits", deposit.clone())),
    )
    .await;
    let mut statuses: Vec<u16> = replies.iter().map(|(status, _)| status.as_u16()).collect();
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        [200, 200, 200, 200, 200, 200, 200, 201],
        "{replies:?}"
    );
    assert_eq!(harness.balance().await, 500);
    harness.assert_ledger_balanced().await;
}

#[tokio::test]
async fn refused_bodies_do_not_echo_parser_messages() {
    let harness = Harness::start().await;
    let (status, body) = harness
        .post(
            &operator(),
            "/v1/deposits",
            json!({"owner": OWNER, "currency": "ZAR", "amountMinor": "1", "reference": "bank-line-0003", "secretField": true}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let detail = body["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.contains("secretField") && !detail.contains("unknown field"),
        "{body}"
    );
    assert_eq!(body["error"], "invalid_request");
}
