//! A route a linked sender calls with its own bearer token.
//!
//! `registerRoute(path, { handler, sender: { channel } })` is how software a
//! person connected — an agent running somewhere else — reaches their data
//! with nobody signed in. What these cover is the boundary: the engine checks
//! the token before any of the script runs, the handler acts as exactly the
//! person the token is linked to and with no more than their grant, and a
//! session the request also carries changes nothing.

mod common;

use aiwebengine::delegation::{self, Scope};
use aiwebengine::repository;
use chrono::Duration;
use common::AdminServer;
use serde_json::{Value, json};

const CHANNEL: &str = "agents";

const SCRIPT: &str = r#"
function post(context) {
  const auth = context.request.auth;
  let wrote = false;
  let writeError = null;
  try {
    personalStorage.setItem("last", context.request.body || "");
    wrote = true;
  } catch (e) {
    writeError = String(e.message || e);
  }
  return {
    status: 200,
    contentType: "application/json",
    body: JSON.stringify({
      userId: auth.userId,
      isAuthenticated: auth.isAuthenticated,
      isAdmin: auth.isAdmin,
      wrote,
      writeError,
    }),
  };
}

// What a solution does when a signed-in person connects an agent: mint a
// token, show it once, and link its digest with a label they will recognise.
function mint(context) {
  const token = crypto.randomToken();
  const invite = personalTasks.inviteLink({
    channel: "agents",
    identity: crypto.hash(token),
    label: "Backup monitor",
  });
  return {
    status: 200,
    contentType: "application/json",
    body: JSON.stringify({ token, linkUrl: invite.linkUrl, label: invite.label }),
  };
}

function init() {
  routeRegistry.registerRoute("/sender/post", {
    handler: "post",
    method: "POST",
    sender: { channel: "agents" },
  });
  routeRegistry.registerRoute("/sender/mint", { handler: "mint", method: "POST" });
}
"#;

async fn a_user(label: &str) -> String {
    aiwebengine::user_repository::upsert_internal_user(
        Some(format!("sender test {}", label)),
        "test".to_string(),
        format!("{}-{}", label, uuid::Uuid::new_v4()),
        "localhost".to_string(),
    )
    .await
    .expect("the account should be created")
}

fn a_token() -> String {
    format!("tok_{}", uuid::Uuid::new_v4().simple())
}

/// A script of its own per test, so links and budgets never meet.
async fn deployed(server: &AdminServer, label: &str) -> String {
    let uri = format!(
        "sender-{}-{}",
        label,
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    server.deploy_script(&uri, SCRIPT).await;
    uri
}

/// Link `token` to a fresh account with `scopes` granted, and answer the
/// account.
async fn linked(script_uri: &str, token: &str, scopes: &[Scope], days: i64) -> String {
    let user_id = a_user("linked").await;
    delegation::grant(&user_id, script_uri, scopes, Duration::days(days))
        .await
        .expect("granted");
    delegation::bind_channel(
        &user_id,
        script_uri,
        CHANNEL,
        &delegation::bearer_identity(token),
        Some("Test agent"),
    )
    .await
    .expect("linked");
    user_id
}

async fn post(server: &AdminServer, token: Option<&str>, body: &str) -> reqwest::Response {
    let mut request = server
        .anonymous()
        .post(server.url("/sender/post"))
        .body(body.to_string());
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request.send().await.expect("the route should answer")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_linked_token_acts_as_its_person_with_nobody_signed_in() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "acts").await;
    let token = a_token();
    let user_id = linked(
        &script_uri,
        &token,
        &[Scope::PersonalStorage, Scope::Write],
        1,
    )
    .await;

    let response = post(&server, Some(&token), "hello").await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("JSON");
    assert_eq!(body["userId"], json!(user_id));
    assert_eq!(body["isAuthenticated"], json!(true));
    // Capped at an ordinary request's tier, as a delegated task is.
    assert_eq!(body["isAdmin"], json!(false));
    assert_eq!(body["wrote"], json!(true), "{}", body["writeError"]);

    assert_eq!(
        repository::get_user_properties_item(&script_uri, &user_id, "last").as_deref(),
        Some("hello"),
        "the write should have landed in the linked person's storage"
    );

    server.shutdown().await;
}

/// Refused before the script runs, and with the same words whether the token
/// is wrong or missing: the route says nothing about which tokens exist.
#[tokio::test(flavor = "multi_thread")]
async fn no_token_or_an_unlinked_one_is_refused_before_the_handler_runs() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "refused").await;
    let token = a_token();
    linked(&script_uri, &token, &Scope::all(), 1).await;

    for (presented, why) in [
        (None, "no token"),
        (Some(a_token()), "a token nobody linked"),
        (Some(String::new()), "an empty token"),
    ] {
        let response = post(&server, presented.as_deref(), "x").await;
        assert_eq!(response.status(), 401, "{}", why);
        assert_eq!(
            response
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer"),
            "{}",
            why
        );
    }

    server.shutdown().await;
}

/// The session a request carries is not consulted: an administrator's
/// cookie neither stands in for a token nor changes who a token acts as.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_on_the_request_changes_nothing() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "session").await;
    let token = a_token();
    let user_id = linked(
        &script_uri,
        &token,
        &[Scope::PersonalStorage, Scope::Write],
        1,
    )
    .await;

    let cookie_only = server
        .post("/sender/post")
        .body("x")
        .send()
        .await
        .expect("answered");
    assert_eq!(cookie_only.status(), 401, "a session is not a sender");

    let both = server
        .post("/sender/post")
        .bearer_auth(&token)
        .body("x")
        .send()
        .await
        .expect("answered");
    assert_eq!(both.status(), 200);
    let body: Value = both.json().await.expect("JSON");
    assert_eq!(
        body["userId"],
        json!(user_id),
        "the token decides who acts, not the cookie beside it"
    );
    assert_eq!(body["isAdmin"], json!(false));

    server.shutdown().await;
}

/// The handler holds what the grant says and no more: a grant without
/// `write` cannot write, as a delegated task with it cannot.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_grant_cannot_write_through_a_sender_route() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "readonly").await;
    let token = a_token();
    let user_id = linked(&script_uri, &token, &[Scope::PersonalStorage], 1).await;

    let response = post(&server, Some(&token), "should not land").await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("JSON");
    assert_eq!(body["wrote"], json!(false));
    assert_eq!(
        repository::get_user_properties_item(&script_uri, &user_id, "last"),
        None
    );

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lapsed_grant_stops_the_sender() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "lapsed").await;
    let token = a_token();
    linked(&script_uri, &token, &Scope::all(), -1).await;

    assert_eq!(post(&server, Some(&token), "x").await.status(), 401);

    server.shutdown().await;
}

/// A link is to one channel of one script. The same token linked elsewhere
/// is nobody here.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_linked_on_another_channel_or_script_is_nobody_here() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "elsewhere").await;
    let other_script = deployed(&server, "other").await;
    let token = a_token();
    let identity = delegation::bearer_identity(&token);

    let user_id = a_user("elsewhere").await;
    delegation::grant(&user_id, &script_uri, &Scope::all(), Duration::days(1))
        .await
        .expect("granted");
    delegation::bind_channel(&user_id, &script_uri, "telegram", &identity, None)
        .await
        .expect("linked on another channel");
    delegation::grant(&user_id, &other_script, &Scope::all(), Duration::days(1))
        .await
        .expect("granted");
    delegation::bind_channel(&user_id, &other_script, CHANNEL, &identity, None)
        .await
        .expect("linked on another script");

    assert_eq!(post(&server, Some(&token), "x").await.status(), 401);

    server.shutdown().await;
}

/// One connected agent in a loop stops itself, and is told when to retry.
#[tokio::test(flavor = "multi_thread")]
async fn a_sender_in_a_loop_runs_out_of_budget() {
    let server = AdminServer::start().await.expect("server should start");
    let script_uri = deployed(&server, "budget").await;
    let token = a_token();
    linked(&script_uri, &token, &[Scope::PersonalStorage], 1).await;

    let mut refused = None;
    for _ in 0..400 {
        let response = post(&server, Some(&token), "x").await;
        if response.status() == 429 {
            refused = Some(response);
            break;
        }
        assert_eq!(response.status(), 200);
    }
    let refused = refused.expect("the budget should run out");
    assert!(
        refused
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .is_some(),
        "a refusal should say when to come back"
    );

    server.shutdown().await;
}

/// The token a script hands out and the identity the engine derives from it
/// agree: `crypto.hash(token)` is what a request bearing it resolves by, and
/// the label the script gave travels with the invitation.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_minted_token_is_linked_under_the_identity_the_engine_derives() {
    let server = AdminServer::start().await.expect("server should start");
    deployed(&server, "mint").await;

    let response = server
        .post("/sender/mint")
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("JSON");
    assert_eq!(body["label"], json!("Backup monitor"));

    let token = body["token"].as_str().expect("a token");
    let link = body["linkUrl"]
        .as_str()
        .and_then(|url| url.strip_prefix("/auth/delegate?link="))
        .expect("an invitation");
    let invitation = delegation::peek_invite(link).await.expect("readable");
    assert_eq!(invitation.channel, CHANNEL);
    assert_eq!(invitation.identity, delegation::bearer_identity(token));
    assert_eq!(invitation.label.as_deref(), Some("Backup monitor"));

    server.shutdown().await;
}
