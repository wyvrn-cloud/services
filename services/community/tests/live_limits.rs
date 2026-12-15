//! A live connection's frames count against its address's messages a minute, as
//! posts do (security review WYV-97): past it, the socket waits for the next
//! minute rather than being closed, so nothing sent on it is lost. A binary of
//! its own: the count is the process's.

use std::sync::Arc;
use std::time::Duration;

use didcomm_agent::Identity;
use futures_util::{SinkExt, StreamExt};
use wyvrn_community::{
    community::Community,
    server::{self, AppState},
    store::Store,
};

#[tokio::test]
async fn frames_past_the_limit_wait_for_the_next_minute_instead_of_closing_the_connection() {
    // Peers here are on this machine: the agent POSTs to public addresses only, unless told (LIB-4).
    didcomm_agent::allow_private_hosts();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let config: wyvrn_community::config::Config = toml::from_str(&format!(
        "[server]\nbind = \"unused\"\npublic_url = \"{url}\"\ntrusted_proxies = [\"10.9.9.9\"]\n[identity]\npath = \"unused\"\n[store]\npath = \"unused\"\n[community]\nname = \"The Workshop\"\n"
    ))
    .unwrap();
    let (agent, did_document) = server::build_agent(&config, Identity::generate().unwrap()).unwrap();
    let community = Community::new(Store::in_memory().unwrap(), config.community.clone(), Some(wyvrn_service::profile::Kept::scratch().unwrap())).unwrap();
    let mut state = AppState::new(agent, Default::default(), community, did_document, didcomm_quickstart::default_resolver());
    // This machine isn't one of its proxies here, so it is counted like any client.
    state.clients = wyvrn_community::clients::Clients::new(&config.trusted_proxies()).unwrap();
    let app = server::router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap() });

    let response = reqwest_websocket::Upgrade::upgrade(reqwest::Client::new().get(url.replacen("http://", "ws://", 1))).send().await.unwrap();
    let mut socket = response.into_websocket().await.unwrap();
    // Not even DIDComm: counted before anything is opened.
    for n in 0..301 {
        socket.send(reqwest_websocket::Message::Text(format!("{{\"junk\":{n}}}"))).await.unwrap();
    }
    // It used to be closed at once with 1013, "try again later". Now nothing is
    // read from it until the minute turns, and it stays open meanwhile (an
    // unidentified socket is still closed at its hello deadline, ten seconds on).
    match tokio::time::timeout(Duration::from_secs(5), socket.next()).await {
        Err(_) => {}
        Ok(Some(Ok(reqwest_websocket::Message::Close { code, .. }))) => panic!("closed past the limit: {}", u16::from(code)),
        Ok(other) => panic!("something came back past the limit: {other:?}"),
    }
}
