//! The whole service against a fake Navidrome. Users and songs here are made up.

use activity_core::SessionKey;
use activity_server::{config::Config, db, router, AppState};
use axum::{extract::Query, routing::get, Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{collections::HashMap, net::SocketAddr};

/// A stand-in for Navidrome's `ping`: accepts alice/bob with token "good-token" or password "secret".
async fn fake_navidrome() -> String {
    async fn ping(Query(q): Query<HashMap<String, String>>) -> Json<Value> {
        let known = matches!(q.get("u").map(String::as_str), Some("alice") | Some("bob") | Some("cara"));
        let good = known && (q.get("t").map(String::as_str) == Some("good-token") && q.contains_key("s") || q.get("p").map(String::as_str) == Some("secret"));
        Json(if good { json!({"subsonic-response": {"status": "ok", "version": "1.16.1"}}) } else { json!({"subsonic-response": {"status": "failed", "error": {"code": 40, "message": "Wrong username or password"}}}) })
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/rest/ping", get(ping))).await.unwrap() });
    format!("http://{addr}")
}

struct Service {
    base: String,
    http: reqwest::Client,
}

async fn start_with(navidrome_url: String) -> Service {
    let config = Config { navidrome_url, bind: String::new(), data_dir: "unused".into(), session_ttl_secs: 3600, client_ip_header: None };
    let state = AppState::new(config, SessionKey::generate(), db::open_in_memory().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    Service { base: format!("http://{addr}/activity/v1"), http: reqwest::Client::new() }
}

async fn start() -> Service {
    start_with(fake_navidrome().await).await
}

impl Service {
    async fn login(&self, user: &str) -> String {
        let r = self.http.post(format!("{}/login", self.base)).json(&json!({"user": user, "token": "good-token", "salt": "abc"})).send().await.unwrap();
        assert_eq!(r.status(), 200, "login for {user}");
        r.json::<Value>().await.unwrap()["session"].as_str().unwrap().to_string()
    }

    fn song(title: &str) -> Value {
        json!({"song_id": "s1", "title": title, "artist": "Fictional Band", "album": "Made Up", "position_ms": 5000, "duration_ms": 200000, "state": "playing", "device": "Desktop"})
    }

    async fn put_presence(&self, session: &str, body: Value) -> reqwest::Response {
        self.http.put(format!("{}/presence", self.base)).bearer_auth(session).json(&body).send().await.unwrap()
    }

    async fn presence(&self, session: &str) -> Vec<Value> {
        self.http.get(format!("{}/presence", self.base)).bearer_auth(session).send().await.unwrap().json().await.unwrap()
    }
}

#[tokio::test]
async fn a_good_login_works_with_token_or_password_and_a_bad_one_does_not() {
    let s = start().await;
    s.login("alice").await;
    let r = s.http.post(format!("{}/login", s.base)).json(&json!({"user": "bob", "password": "secret"})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let r = s.http.post(format!("{}/login", s.base)).json(&json!({"user": "alice", "token": "bad", "salt": "x"})).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = s.http.post(format!("{}/login", s.base)).json(&json!({"user": "mallory", "password": "secret"})).send().await.unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn malformed_logins_are_refused_before_asking_navidrome() {
    let s = start().await;
    for body in [json!({"user": "", "password": "x"}), json!({"user": "alice"}), json!({"user": "alice", "token": "t"}), json!({"user": "alice", "token": "t", "salt": "s", "password": "p"}), json!({"user": "a\nb", "password": "x"}), json!({"user": "alice", "password": "x".repeat(600)})] {
        let r = s.http.post(format!("{}/login", s.base)).json(&body).send().await.unwrap();
        assert_eq!(r.status(), 400, "{body}");
    }
}

#[tokio::test]
async fn too_many_wrong_logins_are_slowed_down() {
    let s = start().await;
    for _ in 0..5 {
        let r = s.http.post(format!("{}/login", s.base)).json(&json!({"user": "alice", "token": "bad", "salt": "x"})).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }
    // Even the right login waits for the window to pass.
    let r = s.http.post(format!("{}/login", s.base)).json(&json!({"user": "alice", "token": "good-token", "salt": "x"})).send().await.unwrap();
    assert_eq!(r.status(), 429);
}

#[tokio::test]
async fn an_unreachable_navidrome_is_a_bad_gateway_not_a_wrong_password() {
    let s = start_with("http://127.0.0.1:1".into()).await;
    let r = s.http.post(format!("{}/login", s.base)).json(&json!({"user": "alice", "password": "secret"})).send().await.unwrap();
    assert_eq!(r.status(), 502);
}

#[tokio::test]
async fn nothing_works_without_a_valid_session() {
    let s = start().await;
    assert_eq!(s.http.get(format!("{}/presence", s.base)).send().await.unwrap().status(), 401);
    assert_eq!(s.http.get(format!("{}/me", s.base)).bearer_auth("nonsense").send().await.unwrap().status(), 401);
    assert_eq!(s.put_presence("nonsense", Service::song("x")).await.status(), 401);
}

#[tokio::test]
async fn people_see_each_others_presence_but_not_their_own() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    assert_eq!(s.put_presence(&a, Service::song("One")).await.status(), 204);
    assert_eq!(s.put_presence(&b, Service::song("Two")).await.status(), 204);
    let seen_by_alice = s.presence(&a).await;
    assert_eq!(seen_by_alice.len(), 1);
    assert_eq!(seen_by_alice[0]["user"], "bob");
    assert_eq!(seen_by_alice[0]["title"], "Two");
    assert_eq!(s.presence(&b).await[0]["user"], "alice");
    // Clearing ends it at once.
    assert_eq!(s.http.delete(format!("{}/presence", s.base)).bearer_auth(&b).send().await.unwrap().status(), 204);
    assert!(s.presence(&a).await.is_empty());
}

#[tokio::test]
async fn switching_sharing_off_hides_you_and_refuses_new_updates() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    s.put_presence(&b, Service::song("Two")).await;
    assert_eq!(s.presence(&a).await.len(), 1);
    let r = s.http.put(format!("{}/me/settings", s.base)).bearer_auth(&b).json(&json!({"share_presence": false})).send().await.unwrap();
    assert_eq!(r.status(), 204);
    assert!(s.presence(&a).await.is_empty());
    assert_eq!(s.put_presence(&b, Service::song("Two")).await.status(), 403);
    let me: Value = s.http.get(format!("{}/me", s.base)).bearer_auth(&b).send().await.unwrap().json().await.unwrap();
    assert_eq!(me["share_presence"], false);
    // And back on.
    s.http.put(format!("{}/me/settings", s.base)).bearer_auth(&b).json(&json!({"share_presence": true})).send().await.unwrap();
    assert_eq!(s.put_presence(&b, Service::song("Two")).await.status(), 204);
}

#[tokio::test]
async fn bad_presence_is_refused() {
    let s = start().await;
    let a = s.login("alice").await;
    assert_eq!(s.put_presence(&a, Service::song(&"x".repeat(400))).await.status(), 400);
    assert_eq!(s.put_presence(&a, Service::song("line\nbreak")).await.status(), 400);
    assert_eq!(s.put_presence(&a, json!({"title": "no song id"})).await.status(), 422);
    let big = "x".repeat(20_000);
    assert_eq!(s.http.put(format!("{}/presence", s.base)).bearer_auth(&a).header("content-type", "application/json").body(format!("{{\"title\":\"{big}\"}}")).send().await.unwrap().status(), 413);
}

#[tokio::test]
async fn the_websocket_pushes_others_presence_and_its_end() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let url = s.base.replace("http://", "ws://") + &format!("/ws?session={a}");
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    // Alice's own updates are not echoed to her; Bob's are pushed.
    s.put_presence(&a, Service::song("Mine")).await;
    s.put_presence(&b, Service::song("Two")).await;
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next()).await.unwrap().unwrap().unwrap();
    let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(v["type"], "presence");
    assert_eq!(v["entry"]["user"], "bob");
    assert_eq!(v["entry"]["title"], "Two");
    s.http.delete(format!("{}/presence", s.base)).bearer_auth(&b).send().await.unwrap();
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next()).await.unwrap().unwrap().unwrap();
    let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
    assert_eq!(v, json!({"type": "presence_ended", "user": "bob"}));
}

#[tokio::test]
async fn the_websocket_needs_a_valid_session() {
    let s = start().await;
    let url = s.base.replace("http://", "ws://") + "/ws?session=nonsense";
    assert!(tokio_tungstenite::connect_async(url).await.is_err());
}

#[tokio::test]
async fn follows_make_a_feed_of_the_people_you_follow() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    s.put_presence(&b, Service::song("Two")).await;
    // Unknown people and yourself cannot be followed.
    assert_eq!(s.http.put(format!("{}/follows/nobody", s.base)).bearer_auth(&a).send().await.unwrap().status(), 404);
    assert_eq!(s.http.put(format!("{}/follows/alice", s.base)).bearer_auth(&a).send().await.unwrap().status(), 400);
    // The feed is empty until you follow someone, then shows them.
    let feed = |session: String| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.get(format!("{base}/feed")).bearer_auth(session).send().await.unwrap().json::<Vec<Value>>().await.unwrap() }
    };
    assert!(feed(a.clone()).await.is_empty());
    assert_eq!(s.http.put(format!("{}/follows/bob", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204);
    assert_eq!(s.http.put(format!("{}/follows/bob", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204); // again is fine
    assert_eq!(feed(a.clone()).await[0]["user"], "bob");
    let f: Value = s.http.get(format!("{}/follows", s.base)).bearer_auth(&a).send().await.unwrap().json().await.unwrap();
    assert_eq!(f, json!({"following": ["bob"], "followers": []}));
    let f: Value = s.http.get(format!("{}/follows", s.base)).bearer_auth(&b).send().await.unwrap().json().await.unwrap();
    assert_eq!(f, json!({"following": [], "followers": ["alice"]}));
    // Unfollowing empties the feed again; bob's presence itself is unchanged.
    assert_eq!(s.http.delete(format!("{}/follows/bob", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204);
    assert!(feed(a.clone()).await.is_empty());
    assert_eq!(s.presence(&a).await.len(), 1);
}

async fn next_event(socket: &mut (impl futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Unpin)) -> Value {
    let msg = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

async fn nothing_more(socket: &mut (impl futures_util::Stream<Item = Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>> + Unpin)) {
    assert!(tokio::time::timeout(std::time::Duration::from_millis(300), socket.next()).await.is_err(), "an event arrived that should not have");
}

impl Service {
    async fn react(&self, session: &str, to: &str, song_id: &str, kind: &str) -> reqwest::Response {
        self.http.post(format!("{}/reactions", self.base)).bearer_auth(session).json(&json!({"to": to, "song_id": song_id, "kind": kind})).send().await.unwrap()
    }
    async fn chat(&self, session: &str, body: &str) -> reqwest::Response {
        self.http.post(format!("{}/chat", self.base)).bearer_auth(session).json(&json!({"body": body})).send().await.unwrap()
    }
    async fn messages(&self, session: &str) -> Vec<Value> {
        self.http.get(format!("{}/chat", self.base)).bearer_auth(session).send().await.unwrap().json().await.unwrap()
    }
}

#[tokio::test]
async fn a_reaction_reaches_only_the_person_playing_the_song() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let url = |session: &str| s.base.replace("http://", "ws://") + &format!("/ws?session={session}");
    let (mut ws_b, _) = tokio_tungstenite::connect_async(url(&b)).await.unwrap();
    let (mut ws_a, _) = tokio_tungstenite::connect_async(url(&a)).await.unwrap();
    s.put_presence(&b, Service::song("Two")).await;
    assert_eq!(next_event(&mut ws_a).await["type"], "presence");
    // Not playing it, yourself, unknown kinds: refused.
    assert_eq!(s.react(&a, "bob", "other-song", "like").await.status(), 409);
    assert_eq!(s.react(&a, "alice", "s1", "like").await.status(), 400);
    assert_eq!(s.react(&a, "bob", "s1", "angry").await.status(), 400);
    assert_eq!(s.react(&a, "nobody", "s1", "like").await.status(), 409);
    // The real thing: bob gets it live, alice gets no echo, and it is in his inbox.
    assert_eq!(s.react(&a, "bob", "s1", "fire").await.status(), 204);
    let v = next_event(&mut ws_b).await;
    assert_eq!((v["type"].as_str(), v["from"].as_str(), v["kind"].as_str(), v["song_id"].as_str()), (Some("reaction"), Some("alice"), Some("fire"), Some("s1")));
    nothing_more(&mut ws_a).await;
    // The same reaction again is accepted but changes nothing (no second event, one inbox row).
    assert_eq!(s.react(&a, "bob", "s1", "fire").await.status(), 204);
    nothing_more(&mut ws_b).await;
    let inbox: Vec<Value> = s.http.get(format!("{}/reactions", s.base)).bearer_auth(&b).send().await.unwrap().json().await.unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0]["from"], "alice");
}

#[tokio::test]
async fn chat_is_posted_listed_limited_and_deleted_only_by_its_writer() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let r = s.chat(&a, "  hello everyone  ").await;
    assert_eq!(r.status(), 200);
    let first: Value = r.json().await.unwrap();
    assert_eq!((first["from"].as_str(), first["body"].as_str()), (Some("alice"), Some("hello everyone")));
    s.chat(&b, "hi alice").await;
    let list = s.messages(&b).await;
    assert_eq!(list.iter().map(|m| m["body"].as_str().unwrap()).collect::<Vec<_>>(), ["hello everyone", "hi alice"]);
    // After an id, only newer ones.
    let id = first["id"].as_i64().unwrap();
    let newer: Vec<Value> = s.http.get(format!("{}/chat?after={id}", s.base)).bearer_auth(&a).send().await.unwrap().json().await.unwrap();
    assert_eq!(newer.len(), 1);
    // Bad text.
    assert_eq!(s.chat(&a, "   ").await.status(), 400);
    assert_eq!(s.chat(&a, &"x".repeat(501)).await.status(), 400);
    assert_eq!(s.chat(&a, "bell\u{7}").await.status(), 400);
    // Only the writer can delete.
    assert_eq!(s.http.delete(format!("{}/chat/{id}", s.base)).bearer_auth(&b).send().await.unwrap().status(), 404);
    assert_eq!(s.http.delete(format!("{}/chat/{id}", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204);
    assert_eq!(s.messages(&b).await.len(), 1);
}

#[tokio::test]
async fn chat_is_rate_limited_per_person() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    for i in 0..5 {
        assert_eq!(s.chat(&a, &format!("m{i}")).await.status(), 200);
    }
    assert_eq!(s.chat(&a, "one too many").await.status(), 429);
    assert_eq!(s.chat(&b, "bob is not limited by alice").await.status(), 200);
}

#[tokio::test]
async fn chat_goes_live_to_others_but_not_to_the_writer() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let url = |session: &str| s.base.replace("http://", "ws://") + &format!("/ws?session={session}");
    let (mut ws_a, _) = tokio_tungstenite::connect_async(url(&a)).await.unwrap();
    let (mut ws_b, _) = tokio_tungstenite::connect_async(url(&b)).await.unwrap();
    let id = s.chat(&a, "hello").await.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    let v = next_event(&mut ws_b).await;
    assert_eq!((v["type"].as_str(), v["message"]["body"].as_str()), (Some("chat"), Some("hello")));
    nothing_more(&mut ws_a).await;
    s.http.delete(format!("{}/chat/{id}", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(next_event(&mut ws_b).await, json!({"type": "chat_deleted", "id": id}));
}

#[tokio::test]
async fn blocking_hides_chat_reactions_presence_and_follows_both_ways() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    s.put_presence(&b, Service::song("Two")).await;
    s.http.put(format!("{}/follows/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    s.chat(&b, "annoying message").await;
    assert_eq!(s.http.put(format!("{}/blocks/alice", s.base)).bearer_auth(&a).send().await.unwrap().status(), 400);
    assert_eq!(s.http.put(format!("{}/blocks/bob", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204);
    let blocks: Vec<String> = s.http.get(format!("{}/blocks", s.base)).bearer_auth(&a).send().await.unwrap().json().await.unwrap();
    assert_eq!(blocks, ["bob"]);
    // Alice no longer sees Bob's chat, presence or feed entry, and Bob no longer sees Alice's presence either way.
    assert!(s.messages(&a).await.is_empty());
    assert_eq!(s.messages(&b).await.len(), 1, "bob still sees the room");
    assert!(s.presence(&a).await.is_empty());
    s.put_presence(&a, Service::song("One")).await;
    assert!(s.presence(&b).await.is_empty());
    let f: Value = s.http.get(format!("{}/follows", s.base)).bearer_auth(&a).send().await.unwrap().json().await.unwrap();
    assert_eq!(f["following"], json!([]));
    // Bob reacting to Alice goes nowhere (and he is not told).
    assert_eq!(s.react(&b, "alice", "s1", "like").await.status(), 204);
    let inbox: Vec<Value> = s.http.get(format!("{}/reactions", s.base)).bearer_auth(&a).send().await.unwrap().json().await.unwrap();
    assert!(inbox.is_empty(), "the blocked person's reaction is dropped without telling them");
    // Unblocking brings it all back.
    s.http.delete(format!("{}/blocks/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(s.messages(&a).await.len(), 1);
    assert_eq!(s.presence(&a).await.len(), 1);
}

impl Service {
    async fn listen_state(&self, session: &str) -> Value {
        self.http.get(format!("{}/listen", self.base)).bearer_auth(session).send().await.unwrap().json().await.unwrap()
    }
}

#[tokio::test]
async fn health_needs_no_login_and_says_only_the_version() {
    let s = start().await;
    let v: Value = s.http.get(format!("{}/health", s.base)).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["status"], "ok");
    assert!(v["version"].as_str().is_some_and(|x| !x.is_empty()));
    assert_eq!(v.as_object().unwrap().len(), 2, "nothing else is revealed");
}

#[tokio::test]
async fn listening_along_needs_someone_playing_and_tells_the_host() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let url = |session: &str| s.base.replace("http://", "ws://") + &format!("/ws?session={session}");
    let (mut ws_b, _) = tokio_tungstenite::connect_async(url(&b)).await.unwrap();
    // Nobody playing, or yourself: refused.
    assert_eq!(s.http.put(format!("{}/listen/bob", s.base)).bearer_auth(&a).send().await.unwrap().status(), 409);
    assert_eq!(s.http.put(format!("{}/listen/alice", s.base)).bearer_auth(&a).send().await.unwrap().status(), 400);
    s.put_presence(&b, Service::song("Two")).await;
    let r = s.http.put(format!("{}/listen/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let entry: Value = r.json().await.unwrap();
    assert_eq!((entry["user"].as_str(), entry["title"].as_str(), entry["position_ms"].as_u64()), (Some("bob"), Some("Two"), Some(5000)));
    assert_eq!(next_event(&mut ws_b).await, json!({"type": "listener_joined", "host": "bob", "listener": "alice"}));
    assert_eq!(s.listen_state(&a).await, json!({"listening_to": "bob", "listeners": []}));
    assert_eq!(s.listen_state(&b).await, json!({"listening_to": null, "listeners": ["alice"]}));
    // Leaving tells the host and clears it.
    assert_eq!(s.http.delete(format!("{}/listen", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204);
    assert_eq!(next_event(&mut ws_b).await, json!({"type": "listener_left", "host": "bob", "listener": "alice"}));
    assert_eq!(s.listen_state(&b).await["listeners"], json!([]));
}

#[tokio::test]
async fn listeners_are_let_go_when_the_host_stops_or_blocks() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let (mut ws_a, _) = tokio_tungstenite::connect_async(s.base.replace("http://", "ws://") + &format!("/ws?session={a}")).await.unwrap();
    s.put_presence(&b, Service::song("Two")).await;
    assert_eq!(next_event(&mut ws_a).await["type"], "presence");
    s.http.put(format!("{}/listen/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    // The host stops: the listener is told and the listening is gone.
    s.http.delete(format!("{}/presence", s.base)).bearer_auth(&b).send().await.unwrap();
    let mut seen_end = false;
    for _ in 0..3 {
        let v = next_event(&mut ws_a).await;
        if v["type"] == "listen_ended" {
            assert_eq!(v, json!({"type": "listen_ended", "host": "bob", "listeners": ["alice"]}));
            seen_end = true;
            break;
        }
    }
    assert!(seen_end, "alice was told the listening ended");
    assert_eq!(s.listen_state(&a).await["listening_to"], json!(null));
    // Blocking ends it too, in either direction, and joining a blocker is refused.
    s.put_presence(&b, Service::song("Two")).await;
    s.http.put(format!("{}/listen/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    s.http.put(format!("{}/blocks/alice", s.base)).bearer_auth(&b).send().await.unwrap();
    assert_eq!(s.listen_state(&a).await["listening_to"], json!(null));
    assert_eq!(s.http.put(format!("{}/listen/bob", s.base)).bearer_auth(&a).send().await.unwrap().status(), 409);
}

#[tokio::test]
async fn a_chat_reply_carries_a_short_look_at_the_message_it_answers() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let first: Value = s.chat(&a, "Who wants to hear the new album tonight?").await.json().await.unwrap();
    let id = first["id"].as_i64().unwrap();
    assert!(first.get("reply").is_none(), "a plain message has no reply field");
    let r = s.http.post(format!("{}/chat", s.base)).bearer_auth(&b).json(&json!({"body": "Me!", "reply_to": id})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let reply: Value = r.json().await.unwrap();
    assert_eq!(reply["reply"], json!({"id": id, "from": "alice", "body": "Who wants to hear the new album tonight?"}));
    // The list carries it too, and a gone message is said to be gone instead of being invented.
    let list = s.messages(&a).await;
    assert_eq!(list[1]["reply"]["from"], "alice");
    assert_eq!(s.http.delete(format!("{}/chat/{id}", s.base)).bearer_auth(&a).send().await.unwrap().status(), 204);
    let list = s.messages(&b).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["reply"], json!({"id": id, "from": null, "body": null}));
    // Replying to a message that does not exist is refused.
    let r = s.http.post(format!("{}/chat", s.base)).bearer_auth(&b).json(&json!({"body": "hello?", "reply_to": 9999})).send().await.unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn a_chat_reply_is_pushed_live_with_its_reference() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let id = s.chat(&a, "first").await.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    let (mut ws_a, _) = tokio_tungstenite::connect_async(s.base.replace("http://", "ws://") + &format!("/ws?session={a}")).await.unwrap();
    s.http.post(format!("{}/chat", s.base)).bearer_auth(&b).json(&json!({"body": "second", "reply_to": id})).send().await.unwrap();
    let v = next_event(&mut ws_a).await;
    assert_eq!((v["type"].as_str(), v["message"]["reply"]["body"].as_str()), (Some("chat"), Some("first")));
}

fn summary() -> Value {
    json!({"plays": 654, "liked": 16, "playlists": 5, "top_artists": [{"name": "Fictional Band", "plays": 89}], "top_genres": [{"name": "Ambient", "plays": 40}]})
}

#[tokio::test]
async fn a_profile_is_shared_seen_by_others_and_gone_when_sharing_stops() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let put = |session: String, body: Value| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.put(format!("{base}/profile")).bearer_auth(session).json(&body).send().await.unwrap().status() }
    };
    let get = |session: String, who: &'static str| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.get(format!("{base}/profile/{who}")).bearer_auth(session).send().await.unwrap() }
    };
    assert_eq!(get(a.clone(), "bob").await.status(), 404, "nothing shared yet");
    assert_eq!(put(b.clone(), summary()).await, 204);
    s.http.put(format!("{}/follows/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    s.put_presence(&b, Service::song("Two")).await;
    let v: Value = get(a.clone(), "bob").await.json().await.unwrap();
    assert_eq!((v["user"].as_str(), v["summary"]["plays"].as_u64(), v["summary"]["top_artists"][0]["name"].as_str()), (Some("bob"), Some(654), Some("Fictional Band")));
    assert_eq!((v["followers"].as_u64(), v["you_follow"].as_bool(), v["playing_now"].as_bool()), (Some(1), Some(true), Some(true)), "alice follows bob: bob has one follower, and you_follow is true for alice");
    assert_eq!((&v["follower_names"], &v["following_names"]), (&json!(["alice"]), &json!([])));
    // Someone (cara) alice blocked is left out of the names she is shown.
    let c = s.login("cara").await;
    s.http.put(format!("{}/follows/bob", s.base)).bearer_auth(&c).send().await.unwrap();
    s.http.put(format!("{}/blocks/cara", s.base)).bearer_auth(&a).send().await.unwrap();
    let v: Value = get(a.clone(), "bob").await.json().await.unwrap();
    assert_eq!((v["followers"].as_u64(), &v["follower_names"]), (Some(2), &json!(["alice"])));
    // Bad input is refused.
    let mut bad = summary();
    bad["top_artists"] = json!((0..6).map(|i| json!({"name": format!("a{i}"), "plays": 1})).collect::<Vec<_>>());
    assert_eq!(put(b.clone(), bad).await, 400);
    // Blocking hides it both ways; switching sharing off removes it.
    s.http.put(format!("{}/blocks/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(get(a.clone(), "bob").await.status(), 404);
    s.http.delete(format!("{}/blocks/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(get(a.clone(), "bob").await.status(), 200);
    s.http.put(format!("{}/me/settings", s.base)).bearer_auth(&b).json(&json!({"share_presence": false})).send().await.unwrap();
    assert_eq!(get(a.clone(), "bob").await.status(), 404);
    assert_eq!(put(b.clone(), summary()).await, 403);
}

/// A real (tiny) picture, made here, so the tests need no files.
fn picture(format: image::ImageFormat, w: u32, h: u32) -> Vec<u8> {
    let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

#[tokio::test]
async fn a_picture_is_made_square_small_and_served_to_others() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    let put = |session: String, bytes: Vec<u8>| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.put(format!("{base}/avatar")).bearer_auth(session).body(bytes).send().await.unwrap() }
    };
    let get = |session: String, who: &'static str| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.get(format!("{base}/avatar/{who}")).bearer_auth(session).send().await.unwrap() }
    };
    assert_eq!(get(a.clone(), "bob").await.status(), 404, "no picture yet");
    // A wide JPEG becomes a 256 x 256 PNG.
    assert_eq!(put(b.clone(), picture(image::ImageFormat::Jpeg, 640, 300)).await.status(), 204);
    let r = get(a.clone(), "bob").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/png");
    let png = r.bytes().await.unwrap();
    let decoded = image::load_from_memory(&png).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (256, 256));
    // Not a picture, a wrong format, and a nothing are refused; it needs a login.
    assert_eq!(put(b.clone(), b"definitely not a picture".to_vec()).await.status(), 400);
    assert_eq!(put(b.clone(), picture(image::ImageFormat::Gif, 8, 8)).await.status(), 400);
    assert_eq!(put(b.clone(), Vec::new()).await.status(), 400);
    assert_eq!(s.http.get(format!("{}/avatar/bob", s.base)).send().await.unwrap().status(), 401);
    // A huge upload is stopped before it is read.
    assert_eq!(put(b.clone(), vec![0u8; 5 * 1024 * 1024]).await.status(), 413);
    // Blocking hides it, and removing it removes it.
    s.http.put(format!("{}/blocks/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(get(a.clone(), "bob").await.status(), 404);
    s.http.delete(format!("{}/blocks/bob", s.base)).bearer_auth(&a).send().await.unwrap();
    assert_eq!(get(a.clone(), "bob").await.status(), 200);
    assert_eq!(s.http.delete(format!("{}/avatar", s.base)).bearer_auth(&b).send().await.unwrap().status(), 204);
    assert_eq!(get(a.clone(), "bob").await.status(), 404);
}

#[tokio::test]
async fn a_party_has_a_dj_who_alone_passes_the_lead_and_only_followed_people_can_be_invited() {
    let s = start().await;
    let (a, b, c) = (s.login("alice").await, s.login("bob").await, s.login("cara").await);
    let call = |method: reqwest::Method, path: String, session: String| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.request(method, format!("{base}{path}")).bearer_auth(session).send().await.unwrap() }
    };
    let state = |session: String| {
        let call = &call;
        async move { call(reqwest::Method::GET, "/party".into(), session).await.json::<Value>().await.unwrap() }
    };
    // Nobody is invited without being followed first.
    assert_eq!(call(reqwest::Method::PUT, "/party/invite/bob".into(), a.clone()).await.status(), 403);
    call(reqwest::Method::PUT, "/follows/bob".into(), a.clone()).await;
    call(reqwest::Method::PUT, "/follows/cara".into(), a.clone()).await;
    assert_eq!(call(reqwest::Method::PUT, "/party/invite/bob".into(), a.clone()).await.status(), 204);
    let st = state(b.clone()).await;
    assert_eq!(st["party"], Value::Null);
    let id = st["invites"][0]["party_id"].as_u64().unwrap();
    assert_eq!(st["invites"][0]["from"], "alice");
    assert_eq!(call(reqwest::Method::PUT, format!("/party/accept/{id}"), b.clone()).await.status(), 200);
    call(reqwest::Method::PUT, "/party/invite/cara".into(), a.clone()).await;
    call(reqwest::Method::PUT, format!("/party/accept/{id}"), c.clone()).await;
    let st = state(c.clone()).await;
    assert_eq!(st["party"]["leader"], "alice");
    assert_eq!(st["party"]["members"], json!(["alice", "bob", "cara"]));
    // Only the DJ passes the lead or removes someone.
    assert_eq!(call(reqwest::Method::PUT, "/party/leader/cara".into(), b.clone()).await.status(), 403);
    assert_eq!(call(reqwest::Method::DELETE, "/party/members/cara".into(), b.clone()).await.status(), 403);
    assert_eq!(call(reqwest::Method::PUT, "/party/leader/bob".into(), a.clone()).await.status(), 200);
    assert_eq!(state(a.clone()).await["party"]["leader"], "bob");
    assert_eq!(call(reqwest::Method::PUT, "/party/leader/alice".into(), a.clone()).await.status(), 403, "alice is no longer the DJ");
    // When the DJ leaves, the longest member takes over; the last one leaving ends the party.
    call(reqwest::Method::DELETE, "/party".into(), b.clone()).await;
    assert_eq!(state(a.clone()).await["party"]["leader"], "alice");
    assert_eq!(state(b.clone()).await["party"], Value::Null);
    assert_eq!(call(reqwest::Method::DELETE, "/party/members/cara".into(), a.clone()).await.status(), 200);
    assert_eq!(state(c.clone()).await["party"], Value::Null);
    // Blocking someone in your party sends them away.
    call(reqwest::Method::PUT, "/party/invite/bob".into(), a.clone()).await;
    let id = state(b.clone()).await["invites"][0]["party_id"].as_u64().unwrap();
    call(reqwest::Method::PUT, format!("/party/accept/{id}"), b.clone()).await;
    call(reqwest::Method::PUT, "/blocks/bob".into(), a.clone()).await;
    assert_eq!(state(b.clone()).await["party"], Value::Null);
}

#[tokio::test]
async fn any_emoji_can_be_a_reaction_and_a_whisper_is_seen_only_by_its_two_people() {
    let s = start().await;
    let (a, b, c) = (s.login("alice").await, s.login("bob").await, s.login("cara").await);
    s.put_presence(&b, Service::song("Two")).await;
    assert_eq!(s.react(&a, "bob", "s1", "emoji:🎉").await.status(), 204);
    assert_eq!(s.react(&a, "bob", "s1", "emoji:hello").await.status(), 400);
    let inbox: Vec<Value> = s.http.get(format!("{}/reactions", s.base)).bearer_auth(&b).send().await.unwrap().json().await.unwrap();
    assert_eq!(inbox[0]["kind"], "emoji:🎉");
    // Whispers: refused to yourself, to strangers and as replies; seen by the two only.
    let whisper = |from: String, to: &str, body: &str| {
        let (http, base, to, body) = (s.http.clone(), s.base.clone(), to.to_string(), body.to_string());
        async move { http.post(format!("{base}/chat")).bearer_auth(from).json(&json!({"body": body, "to": to})).send().await.unwrap() }
    };
    assert_eq!(whisper(a.clone(), "alice", "hi").await.status(), 400);
    assert_eq!(whisper(a.clone(), "nobody", "hi").await.status(), 404);
    let r = whisper(a.clone(), "bob", "psst").await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["to"], "bob");
    assert_eq!(s.messages(&a).await.len(), 1);
    assert_eq!(s.messages(&b).await.len(), 1);
    assert!(s.messages(&c).await.is_empty(), "cara must not see it");
    // Blocking ends whispers both ways.
    s.http.put(format!("{}/blocks/alice", s.base)).bearer_auth(&b).send().await.unwrap();
    assert_eq!(whisper(a.clone(), "bob", "again").await.status(), 403);
}

#[tokio::test]
async fn a_song_suggestion_is_a_whisper_that_carries_the_song() {
    let s = start().await;
    let (a, b, c) = (s.login("alice").await, s.login("bob").await, s.login("cara").await);
    let post = |from: String, body: Value| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.post(format!("{base}/chat")).bearer_auth(from).json(&body).send().await.unwrap() }
    };
    // A song needs a person, and never goes to yourself.
    assert_eq!(post(a.clone(), json!({"body": "Two", "song_id": "s1"})).await.status(), 400);
    assert_eq!(post(a.clone(), json!({"body": "Two", "song_id": "s1", "to": "alice"})).await.status(), 400);
    assert_eq!(post(a.clone(), json!({"body": "Two", "song_id": "", "to": "bob"})).await.status(), 400);
    assert_eq!(post(a.clone(), json!({"body": "Two", "song_id": "s1", "to": "bob"})).await.status(), 200);
    let got = s.messages(&b).await;
    assert_eq!((got[0]["song_id"].as_str(), got[0]["to"].as_str()), (Some("s1"), Some("bob")));
    assert!(s.messages(&c).await.is_empty());
}

#[tokio::test]
async fn nobody_can_quote_a_whisper_they_cannot_see_or_block_themselves_in_another_case() {
    let s = start().await;
    let (a, b, c) = (s.login("alice").await, s.login("bob").await, s.login("cara").await);
    let post = |from: String, body: Value| {
        let (http, base) = (s.http.clone(), s.base.clone());
        async move { http.post(format!("{base}/chat")).bearer_auth(from).json(&body).send().await.unwrap() }
    };
    let id = post(a.clone(), json!({"body": "psst", "to": "bob"})).await.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    assert_eq!(post(c.clone(), json!({"body": "what?", "reply_to": id})).await.status(), 400, "cara cannot see it");
    assert_eq!(post(b.clone(), json!({"body": "ok", "reply_to": id})).await.status(), 200, "bob can");
    assert_eq!(s.http.put(format!("{}/blocks/ALICE", s.base)).bearer_auth(&a).send().await.unwrap().status(), 400);
}

#[tokio::test]
async fn an_emoji_sticks_to_the_message_and_the_same_call_takes_it_off() {
    let s = start().await;
    let (a, b, c) = (s.login("alice").await, s.login("bob").await, s.login("cara").await);
    let id = s.chat(&a, "hello").await.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    let react = |who: String, id: i64, emoji: &str| {
        let (http, base, emoji) = (s.http.clone(), s.base.clone(), emoji.to_string());
        async move { http.put(format!("{base}/chat/{id}/reactions")).bearer_auth(who).json(&json!({"emoji": emoji})).send().await.unwrap() }
    };
    assert_eq!(react(b.clone(), id, "hi").await.status(), 400, "text is not an emoji");
    assert_eq!(react(b.clone(), 9999, "🎉").await.status(), 404);
    assert_eq!(react(b.clone(), id, "🎉").await.status(), 204);
    assert_eq!(react(c.clone(), id, "🎉").await.status(), 204);
    assert_eq!(react(c.clone(), id, "🔥").await.status(), 204);
    let seen = s.messages(&b).await;
    assert_eq!(seen[0]["reactions"], json!([{"emoji": "🎉", "count": 2, "mine": true}, {"emoji": "🔥", "count": 1, "mine": false}]));
    // The same emoji again takes it off.
    assert_eq!(react(b.clone(), id, "🎉").await.status(), 204);
    assert_eq!(s.messages(&a).await[0]["reactions"], json!([{"emoji": "🎉", "count": 1, "mine": false}, {"emoji": "🔥", "count": 1, "mine": false}]));
    // A whisper's emoji are for its two people.
    let w = s.http.post(format!("{}/chat", s.base)).bearer_auth(&a).json(&json!({"body": "psst", "to": "bob"})).send().await.unwrap().json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    assert_eq!(react(c.clone(), w, "🎉").await.status(), 404);
    assert_eq!(react(b.clone(), w, "🎉").await.status(), 204);
}

#[tokio::test]
async fn a_sealed_login_is_handed_over_once_and_needs_no_login() {
    let svc = start().await;
    let id = "AbCdEfGhIjKlMnOpQrStUv"; // 22 characters
    let url = format!("{}/pair/{id}", svc.base);
    // Nothing yet: the one who waits is told so.
    assert_eq!(svc.http.get(&url).send().await.unwrap().status(), 404);
    // Sent without any session.
    assert_eq!(svc.http.put(&url).body(vec![1u8, 2, 3, 4]).send().await.unwrap().status(), 204);
    // Nobody can overwrite it.
    assert_eq!(svc.http.put(&url).body(vec![9u8]).send().await.unwrap().status(), 409);
    // The first read gets the bytes, the second finds nothing.
    let got = svc.http.get(&url).send().await.unwrap();
    assert_eq!(got.status(), 200);
    assert_eq!(got.bytes().await.unwrap().as_ref(), &[1u8, 2, 3, 4]);
    assert_eq!(svc.http.get(&url).send().await.unwrap().status(), 404);
}

#[tokio::test]
async fn a_pairing_refuses_bad_ids_and_sizes() {
    let svc = start().await;
    assert_eq!(svc.http.put(format!("{}/pair/short", svc.base)).body(vec![1u8]).send().await.unwrap().status(), 400);
    assert_eq!(svc.http.get(format!("{}/pair/not*a*valid*id*here!!", svc.base)).send().await.unwrap().status(), 400);
    let id = "ZyXwVuTsRqPoNmLkJiHgFe";
    assert_eq!(svc.http.put(format!("{}/pair/{id}", svc.base)).body(Vec::<u8>::new()).send().await.unwrap().status(), 400);
    assert_eq!(svc.http.put(format!("{}/pair/{id}", svc.base)).body(vec![0u8; 4096]).send().await.unwrap().status(), 400);
}

#[tokio::test]
async fn the_pairing_limit_counts_each_client_behind_a_proxy_separately() {
    let config = Config { navidrome_url: "http://127.0.0.1:1".into(), bind: String::new(), data_dir: "unused".into(), session_ttl_secs: 3600, client_ip_header: Some("x-forwarded-for".into()) };
    let state = AppState::new(config, SessionKey::generate(), db::open_in_memory().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state).into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    let http = reqwest::Client::new();
    let put = |n: u32, client: &str| {
        let id = format!("{:0>22}", n);
        http.put(format!("http://{addr}/activity/v1/pair/{id}")).header("x-forwarded-for", client).body(vec![1u8]).send()
    };
    // One client uses up its twenty a minute ...
    for n in 0..20 {
        assert_eq!(put(n, "203.0.113.7").await.unwrap().status(), 204);
    }
    assert_eq!(put(20, "203.0.113.7").await.unwrap().status(), 429);
    // ... and another one, through the same proxy, is not held back by it.
    assert_eq!(put(21, "203.0.113.8").await.unwrap().status(), 204);
}

#[tokio::test]
async fn a_users_devices_hand_each_other_music_and_nobody_else_can() {
    let s = start().await;
    let (alice, bob) = (s.login("alice").await, s.login("bob").await);
    let url = |p: &str| format!("{}/{p}", s.base);
    for (id, kind) in [("desk-0001", "computer"), ("phone-001", "phone")] {
        let r = s.http.put(url(&format!("devices/{id}"))).bearer_auth(&alice).json(&json!({"kind": kind})).send().await.unwrap();
        assert_eq!(r.status(), 204);
    }
    let mine: Vec<Value> = s.http.get(url("devices")).bearer_auth(&alice).send().await.unwrap().json().await.unwrap();
    assert_eq!(mine.len(), 2);
    let theirs: Vec<Value> = s.http.get(url("devices")).bearer_auth(&bob).send().await.unwrap().json().await.unwrap();
    assert!(theirs.is_empty());

    let play = json!({"kind": "play", "from": "phone-001", "songs": [{"id": "s1", "title": "One"}], "index": 0, "position_ms": 1500, "playing": true});
    let denied = s.http.post(url("devices/desk-0001/inbox")).bearer_auth(&bob).json(&play).send().await.unwrap();
    assert_eq!(denied.status(), 404, "another user's device is not there");

    // The computer waits; what the phone leaves arrives at once, and only then is the phone told it went through.
    let waiter = |s: &Service, wait: u64| {
        let (http, url, session) = (s.http.clone(), format!("{}/devices/desk-0001/inbox?wait={wait}", s.base), alice.clone());
        tokio::spawn(async move { http.get(url).bearer_auth(session).send().await.unwrap().json::<Value>().await.unwrap() })
    };
    let old = waiter(&s, 20);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let waiting = waiter(&s, 20);
    assert!(old.await.unwrap()["command"].is_null(), "an older request ends when a newer one starts");
    let started = std::time::Instant::now();
    let r = s.http.post(url("devices/desk-0001/inbox")).bearer_auth(&alice).json(&play).send().await.unwrap();
    assert_eq!(r.status(), 204);
    let got = waiting.await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(got["command"]["songs"][0]["title"], "One");
    let empty: Value = s.http.get(url("devices/desk-0001/inbox")).bearer_auth(&alice).send().await.unwrap().json().await.unwrap();
    assert!(empty["command"].is_null());

    // A device that is listed but not listening takes nothing: the sender hears that, and the command is taken back.
    let r = s.http.post(url("devices/desk-0001/inbox")).bearer_auth(&alice).json(&play).send().await.unwrap();
    assert_eq!(r.status(), 404);
    let later: Value = s.http.get(url("devices/desk-0001/inbox")).bearer_auth(&alice).send().await.unwrap().json().await.unwrap();
    assert!(later["command"].is_null());

    // A device that leaves while a command waits for it has taken nothing.
    let (http, to, session, body) = (s.http.clone(), url("devices/desk-0001/inbox"), alice.clone(), play.clone());
    let leaving = tokio::spawn(async move { http.post(to).bearer_auth(session).json(&body).send().await.unwrap().status() });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(s.http.delete(url("devices/desk-0001")).bearer_auth(&alice).send().await.unwrap().status(), 204);
    assert_eq!(leaving.await.unwrap(), 404);
    assert_eq!(s.http.put(url("devices/desk-0001")).bearer_auth(&alice).json(&json!({"kind": "computer"})).send().await.unwrap().status(), 204);

    // A full queue is far bigger than the other requests may be.
    let long = "x".repeat(200);
    let songs: Vec<Value> = (0..200).map(|i| json!({"id": format!("s{i}"), "title": long, "artist": long, "album": long})).collect();
    let full = json!({"kind": "play", "from": "phone-001", "songs": songs, "index": 199, "position_ms": 0, "playing": true});
    assert!(serde_json::to_vec(&full).unwrap().len() > 100 * 1024);
    let waiting = waiter(&s, 20);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(s.http.post(url("devices/desk-0001/inbox")).bearer_auth(&alice).json(&full).send().await.unwrap().status(), 204);
    assert_eq!(waiting.await.unwrap()["command"]["songs"].as_array().unwrap().len(), 200);

    let bad = json!({"kind": "play", "from": "phone-001", "songs": [], "index": 0, "position_ms": 0, "playing": true});
    assert_eq!(s.http.post(url("devices/desk-0001/inbox")).bearer_auth(&alice).json(&bad).send().await.unwrap().status(), 400);
    assert_eq!(s.http.get(url("devices/never-seen/inbox")).bearer_auth(&alice).send().await.unwrap().status(), 404);
    assert_eq!(s.http.delete(url("devices/desk-0001")).bearer_auth(&alice).send().await.unwrap().status(), 204);
    assert_eq!(s.http.post(url("devices/desk-0001/inbox")).bearer_auth(&alice).json(&play).send().await.unwrap().status(), 404);
}

/// A receiver that says it will confirm: the sender hears "sent" only once it did.
#[tokio::test]
async fn a_hand_over_counts_only_once_the_receiver_confirms_it() {
    let s = start().await;
    let alice = s.login("alice").await;
    let url = |p: &str| format!("{}/{p}", s.base);
    assert_eq!(s.http.put(url("devices/phone-001")).bearer_auth(&alice).json(&json!({"kind": "phone"})).send().await.unwrap().status(), 204);
    let play = json!({"kind": "play", "from": "desk-0001", "songs": [{"id": "s1", "title": "One"}], "index": 0, "position_ms": 0, "playing": true});
    let waiter = || {
        let (http, to, session) = (s.http.clone(), url("devices/phone-001/inbox?wait=20&confirm=true"), alice.clone());
        tokio::spawn(async move { http.get(to).bearer_auth(session).send().await.unwrap().json::<Value>().await.unwrap() })
    };
    let sender = || {
        let (http, to, session, body) = (s.http.clone(), url("devices/phone-001/inbox"), alice.clone(), play.clone());
        tokio::spawn(async move { http.post(to).bearer_auth(session).json(&body).send().await.unwrap().status() })
    };
    let confirm = |ticket: u64| s.http.post(url(&format!("devices/phone-001/inbox/{ticket}"))).bearer_auth(&alice).send();
    let pause = || tokio::time::sleep(std::time::Duration::from_millis(300));

    // Taken and confirmed: the sender is answered only after the confirmation.
    let waiting = waiter();
    pause().await;
    let sending = sender();
    let got = waiting.await.unwrap();
    assert_eq!(got["command"]["songs"][0]["title"], "One");
    let ticket = got["ticket"].as_u64().expect("a ticket to confirm with");
    pause().await;
    assert!(!sending.is_finished(), "handed over is not received");
    assert_eq!(confirm(ticket).await.unwrap().status(), 204);
    assert_eq!(sending.await.unwrap(), 204);
    assert_eq!(confirm(ticket).await.unwrap().status(), 204, "saying it again changes nothing");
    assert_eq!(confirm(ticket + 1).await.unwrap().status(), 410, "a ticket nobody was given");

    // Taken by a request whose app never hears the answer (its network was cut): the sender is told it did not go through,
    // a late confirmation is refused, and the command is gone.
    let waiting = waiter();
    pause().await;
    let started = std::time::Instant::now();
    let sending = sender();
    let ticket = waiting.await.unwrap()["ticket"].as_u64().unwrap();
    assert_eq!(sending.await.unwrap(), 404);
    assert!(started.elapsed() >= std::time::Duration::from_secs(5));
    assert_eq!(confirm(ticket).await.unwrap().status(), 410);
    let later: Value = s.http.get(url("devices/phone-001/inbox?confirm=true")).bearer_auth(&alice).send().await.unwrap().json().await.unwrap();
    assert!(later["command"].is_null() && later.get("ticket").is_none());

    // A newer command takes the place of one still on its way: the older sender is not told it arrived.
    let first = sender();
    pause().await;
    let second = sender();
    assert_eq!(first.await.unwrap(), 404);
    let got = waiter().await.unwrap();
    assert_eq!(confirm(got["ticket"].as_u64().unwrap()).await.unwrap().status(), 204);
    assert_eq!(second.await.unwrap(), 204);

    // Only the signed-in user's own devices.
    let bob = s.login("bob").await;
    assert_eq!(s.http.post(url("devices/phone-001/inbox/1")).bearer_auth(&bob).send().await.unwrap().status(), 410);
}

#[tokio::test]
async fn the_djs_state_reaches_waiting_members_and_old_apps_are_told_to_update() {
    let s = start().await;
    let (a, b, c) = (s.login("alice").await, s.login("bob").await, s.login("cara").await);
    let new = |method: reqwest::Method, path: &str, session: &str| s.http.request(method, format!("{}{path}", s.base)).bearer_auth(session).header("X-SoundEra-Party", "2");
    for who in ["bob", "cara"] {
        new(reqwest::Method::PUT, &format!("/follows/{who}"), &a).send().await.unwrap();
    }
    new(reqwest::Method::PUT, "/party/invite/bob", &a).send().await.unwrap();
    let id = new(reqwest::Method::GET, "/party", &b).send().await.unwrap().json::<Value>().await.unwrap()["invites"][0]["party_id"].as_u64().unwrap();
    assert_eq!(new(reqwest::Method::PUT, &format!("/party/accept/{id}"), &b).send().await.unwrap().status(), 200);
    // The time call needs no login.
    let t = s.http.get(format!("{}/time", s.base)).send().await.unwrap().json::<Value>().await.unwrap();
    assert!(t["now_ms"].as_u64().unwrap() > 0);
    // Bob waits for a change; alice (the DJ) writes the state, and bob's request answers with it.
    let rev = new(reqwest::Method::GET, "/party/sync", &b).send().await.unwrap().json::<Value>().await.unwrap()["revision"].as_u64().unwrap();
    let waiting = new(reqwest::Method::GET, &format!("/party/sync?after={rev}&wait=10"), &b).send();
    let write = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let r = new(reqwest::Method::PUT, "/party/sync", &a).body(r#"{"now":{"song":{"id":"s1"},"playing":true,"position_ms":1000,"at_ms":5}}"#).send().await.unwrap();
        assert_eq!(r.status(), 200);
    };
    let started = std::time::Instant::now();
    let (got, ()) = tokio::join!(waiting, write);
    let got = got.unwrap().json::<Value>().await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "answered at the change, not at the end of the wait");
    assert_eq!(got["sync"]["now"]["song"]["id"], "s1");
    assert_eq!(got["sync"]["dj"], "alice");
    assert_eq!(got["sync"]["revision"], got["revision"]);
    // Only the DJ writes.
    assert_eq!(new(reqwest::Method::PUT, "/party/sync", &b).body("{}").send().await.unwrap().status(), 403);
    // An old app (no header) cannot join a party with a shared state, and gets a whisper saying why.
    new(reqwest::Method::PUT, "/party/invite/cara", &a).send().await.unwrap();
    let old = |method: reqwest::Method, path: &str| s.http.request(method, format!("{}{path}", s.base)).bearer_auth(&c);
    assert_eq!(old(reqwest::Method::PUT, &format!("/party/accept/{id}")).send().await.unwrap().status(), 426);
    let chat = old(reqwest::Method::GET, "/chat").send().await.unwrap().json::<Value>().await.unwrap();
    assert!(chat.as_array().unwrap().iter().any(|m| m["body"].as_str().unwrap_or("").contains("newer SoundEra") && m["to"] == "cara"), "{chat}");
    // Trying again does not whisper again: an old app cannot fill the DJ's chat.
    assert_eq!(old(reqwest::Method::PUT, &format!("/party/accept/{id}")).send().await.unwrap().status(), 426);
    let chat = old(reqwest::Method::GET, "/chat").send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(chat.as_array().unwrap().iter().filter(|m| m["body"].as_str().unwrap_or("").contains("newer SoundEra")).count(), 1, "{chat}");
    // One user holds a few waiting requests at most; one past that is answered at once.
    let rev = new(reqwest::Method::GET, "/party/sync", &b).send().await.unwrap().json::<Value>().await.unwrap()["revision"].as_u64().unwrap();
    let path = format!("/party/sync?after={rev}&wait=3");
    let holders: Vec<_> = (0..4).map(|_| new(reqwest::Method::GET, &path, &b).send()).collect();
    let extra = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let started = std::time::Instant::now();
        new(reqwest::Method::GET, &path, &b).send().await.unwrap();
        started.elapsed()
    };
    let (took, _) = tokio::join!(extra, futures_util::future::join_all(holders));
    assert!(took < std::time::Duration::from_secs(2), "the fifth request did not wait: {took:?}");
}

// ---- mixes ----

/// The UTC date, `days` from today.
fn day(days: i64) -> String {
    let n = (activity_server::now_ms() / 86_400_000) as i64 + days;
    let (mut y, mut left) = (1970, n);
    let leap = |y: i64| y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    while left >= if leap(y) { 366 } else { 365 } {
        left -= if leap(y) { 366 } else { 365 };
        y += 1;
    }
    let months = [31, if leap(y) { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut m = 0;
    while left >= months[m] {
        left -= months[m];
        m += 1;
    }
    format!("{y:04}-{:02}-{:02}", m + 1, left + 1)
}

fn heard(songs: &[(&str, u32)]) -> Value {
    json!(songs.iter().map(|(s, p)| json!({"song": s, "artist": "a", "plays": p, "starred": false})).collect::<Vec<_>>())
}

impl Service {
    async fn put(&self, session: &str, path: &str, body: Value) -> reqwest::Response {
        self.http.put(format!("{}/{path}", self.base)).bearer_auth(session).json(&body).send().await.unwrap()
    }

    async fn share_mixes(&self, session: &str, on: bool) -> Value {
        let r = self.put(session, "mixes/share", json!({"on": on})).await;
        assert_eq!(r.status(), 200);
        r.json().await.unwrap()
    }

    async fn listen_to(&self, session: &str, songs: &[(&str, u32)]) -> reqwest::StatusCode {
        self.put(session, "mixes/listening", json!({"date": day(0), "songs": heard(songs)})).await.status()
    }

    async fn mixes(&self, session: &str) -> Value {
        let r = self.http.get(format!("{}/mixes?date={}", self.base, day(0))).bearer_auth(session).send().await.unwrap();
        assert_eq!(r.status(), 200);
        r.json().await.unwrap()
    }

    /// Signed in, sharing, and these plays sent.
    async fn sharer(&self, user: &str, songs: &[(&str, u32)]) -> String {
        let s = self.login(user).await;
        self.share_mixes(&s, true).await;
        assert_eq!(self.listen_to(&s, songs).await, 204);
        s
    }
}

#[tokio::test]
async fn listening_is_refused_until_sharing_is_on() {
    let s = start().await;
    let (a, b) = (s.login("alice").await, s.login("bob").await);
    assert_eq!(s.listen_to(&a, &[("s1", 3)]).await, 403);
    s.share_mixes(&a, true).await;
    assert_eq!(s.listen_to(&a, &[("s1", 3)]).await, 204);
    let seen = s.mixes(&a).await;
    assert_eq!((seen["share"].clone(), seen["listened"].clone()), (json!(true), json!(day(0))));
    let bob = s.mixes(&b).await;
    assert_eq!((bob["share"].clone(), bob["listened"].clone(), bob["today"]["candidates"].clone()), (json!(false), Value::Null, json!([])));
}

#[tokio::test]
async fn candidates_come_from_other_sharers_and_stay_for_the_day() {
    let s = start().await;
    let b = s.sharer("bob", &[("s2", 5)]).await;
    s.login("cara").await;
    let a = s.sharer("alice", &[("s1", 5)]).await;
    assert_eq!(s.mixes(&a).await["today"]["candidates"], json!(["s2"]));
    assert_eq!(s.listen_to(&b, &[("s2", 5), ("s3", 9)]).await, 204);
    assert_eq!(s.mixes(&a).await["today"]["candidates"], json!(["s2"]));
}

#[tokio::test]
async fn a_blocked_pair_gives_each_other_nothing() {
    let s = start().await;
    let b = s.sharer("bob", &[("s2", 5)]).await;
    let a = s.sharer("alice", &[("s1", 5)]).await;
    assert_eq!(s.put(&a, "blocks/bob", json!({})).await.status(), 204);
    assert_eq!(s.mixes(&a).await["today"]["candidates"], json!([]));
    assert_eq!(s.mixes(&b).await["today"]["candidates"], json!([]));
}

#[tokio::test]
async fn the_first_list_and_the_first_playlist_win() {
    let s = start().await;
    let a = s.sharer("alice", &[("s1", 5)]).await;
    let list = |songs: Value| s.put(&a, "mixes/today", json!({"date": day(0), "songs": songs}));
    assert_eq!(list(json!(["x", "y"])).await.json::<Value>().await.unwrap()["songs"], json!(["x", "y"]));
    assert_eq!(list(json!(["z"])).await.json::<Value>().await.unwrap()["songs"], json!(["x", "y"]));
    let playlist = |body: Value| s.put(&a, "mixes/playlist", body);
    assert_eq!(playlist(json!({"mix": "today", "playlist": "p1"})).await.json::<Value>().await.unwrap()["playlist"], "p1");
    assert_eq!(playlist(json!({"mix": "today", "playlist": "p2"})).await.json::<Value>().await.unwrap()["playlist"], "p1");
    assert_eq!(playlist(json!({"mix": "today", "playlist": "p2", "replaces": "other"})).await.json::<Value>().await.unwrap()["playlist"], "p1");
    assert_eq!(playlist(json!({"mix": "today", "playlist": "p2", "replaces": "p1"})).await.json::<Value>().await.unwrap()["playlist"], "p2");
    assert_eq!(s.put(&a, "mixes/written", json!({"mix": "today", "date": day(0)})).await.status(), 204);
    let today = s.mixes(&a).await["today"].clone();
    assert_eq!((today["songs"].clone(), today["playlist"].clone(), today["written"].clone()), (json!(["x", "y"]), json!("p2"), json!(day(0))));
    // A device a day behind does not take the date back.
    assert_eq!(s.put(&a, "mixes/written", json!({"mix": "today", "date": day(-1)})).await.status(), 204);
    assert_eq!(s.mixes(&a).await["today"]["written"], json!(day(0)));
}

#[tokio::test]
async fn the_last_two_weeks_are_told_as_recent() {
    let s = start().await;
    let a = s.sharer("alice", &[("s1", 5)]).await;
    assert_eq!(s.put(&a, "mixes/today", json!({"date": day(-1), "songs": ["old"]})).await.status(), 200);
    let today = s.mixes(&a).await["today"].clone();
    assert_eq!((today["recent"].clone(), today["songs"].clone()), (json!(["old"]), Value::Null));
}

#[tokio::test]
async fn switching_off_forgets_and_returns_the_playlists() {
    let s = start().await;
    let b = s.sharer("bob", &[("s2", 5)]).await;
    assert_eq!(s.put(&b, "mixes/today", json!({"date": day(0), "songs": ["x"]})).await.status(), 200);
    assert_eq!(s.put(&b, "mixes/playlist", json!({"mix": "today", "playlist": "p1"})).await.status(), 200);
    assert_eq!(s.share_mixes(&b, false).await["playlists"], json!(["p1"]));
    let after = s.mixes(&b).await;
    assert_eq!((after["share"].clone(), after["listened"].clone(), after["today"]["songs"].clone(), after["today"]["playlist"].clone()), (json!(false), Value::Null, Value::Null, Value::Null));
    let a = s.sharer("alice", &[("s1", 5)]).await;
    assert_eq!(s.mixes(&a).await["today"]["candidates"], json!([]));
}

#[tokio::test]
async fn a_far_date_or_a_long_list_is_refused() {
    let s = start().await;
    let a = s.sharer("alice", &[("s1", 5)]).await;
    assert_eq!(s.http.get(format!("{}/mixes?date=2020-01-01", s.base)).bearer_auth(&a).send().await.unwrap().status(), 400);
    assert_eq!(s.put(&a, "mixes/listening", json!({"date": "2020-01-01", "songs": []})).await.status(), 400);
    assert_eq!(s.put(&a, "mixes/today", json!({"date": "2020-01-01", "songs": ["x"]})).await.status(), 400);
    let many: Vec<String> = (0..61).map(|i| format!("s{i}")).collect();
    assert_eq!(s.put(&a, "mixes/today", json!({"date": day(0), "songs": many})).await.status(), 400);
    assert_eq!(s.put(&a, "mixes/playlist", json!({"mix": "else", "playlist": "p"})).await.status(), 400);
    // A long listening history is not stopped by the small limit of the other calls.
    let long: Vec<(String, u32)> = (0..5000).map(|i| (format!("song-{i}"), 2)).collect();
    let long: Vec<(&str, u32)> = long.iter().map(|(s, p)| (s.as_str(), *p)).collect();
    assert_eq!(s.listen_to(&a, &long).await, 204);
}
