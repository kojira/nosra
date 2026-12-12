//! NIP-65 delivery of signed public notes and channel messages.
use super::RelayPool;
use crate::{cluster::normalize_relay_url, store::FeedNote};
use futures_util::{stream, SinkExt, StreamExt};
use nostr::prelude::{Event, Kind};
use std::{collections::BTreeSet, net::IpAddr, sync::Arc, time::Duration};
use tokio::{net::{lookup_host, TcpStream}, sync::Semaphore, time::{sleep, timeout}};
use tokio_tungstenite::{client_async_tls_with_config, tungstenite::Message, Connector};

pub(super) struct Routes {
    posts: Arc<Semaphore>,
    sockets: Semaphore,
}

impl Default for Routes {
    fn default() -> Self {
        Self { posts: Arc::new(Semaphore::new(16)), sockets: Semaphore::new(6) }
    }
}

#[cfg(test)]
mod tests;

type Urls = BTreeSet<String>;

fn destinations(list: &FeedNote, direction: &str) -> Urls {
    list.tags.iter().filter(|t| {
        t.first().is_some_and(|k| k == "r") && t.get(2).is_none_or(|m| m == direction || m.is_empty())
    }).filter_map(|t| normalize_relay_url(t.get(1)?)).collect()
}

impl RelayPool {
    pub(crate) fn publish_signed(self: &Arc<Self>, event: &Event, json: &str) -> Vec<String> {
        if !matches!(event.kind, Kind::TextNote | Kind::ChannelMessage) {
            return self.publish(json);
        }
        let list = self.store.relay_metadata(&event.pubkey.to_hex());
        let pool: Urls = self.urls().into_iter().collect();
        let writes = list.as_ref().filter(|l| !destinations(l, "read").is_empty() || !destinations(l, "write").is_empty())
            .map(|l| destinations(l, "write")).unwrap_or_else(|| pool.clone());
        let metadata = list.and_then(|l| self.store.event_json(&l.id)).map(|s| format!(r#"["EVENT",{s}]"#));
        let pooled: Urls = writes.intersection(&pool).cloned().collect();
        let sent = self.publish_to(json, &pooled, metadata.as_deref());
        // Cluster mode or a recently changed list may leave some writes outside the pool.
        let extra: Urls = writes.difference(&pool).cloned().collect();
        let people: BTreeSet<_> = event.tags.public_keys().filter(|pk| pk != &event.pubkey).map(|pk| pk.to_hex()).collect();
        if people.is_empty() && extra.is_empty() { return sent; }
        let Ok(permit) = self.routes.posts.clone().try_acquire_owned() else { return sent };
        let msg = format!(r#"["EVENT",{json}]"#);
        let id = event.id.to_hex();
        let this = self.clone();
        self.rt.spawn(async move {
            let _permit = permit;
            // Never make an author's delivery depend on a recipient metadata query.
            let recipients = async {
                let mut inboxes = Urls::new();
                this.inboxes(people, &mut inboxes).await;
                inboxes.retain(|url| !writes.contains(url));
                this.send_extras(inboxes, &msg, &id, metadata.as_deref()).await;
            };
            tokio::join!(this.send_extras(extra, &msg, &id, metadata.as_deref()), recipients);
        });
        sent
    }

    async fn send_extras(&self, urls: Urls, msg: &str, id: &str, metadata: Option<&str>) {
        let deliveries = stream::iter(urls.into_iter().take(64)).for_each_concurrent(4, |url| async move {
            let Ok(_socket) = self.routes.sockets.acquire().await else { return };
            if let Ok(Some(())) = timeout(Duration::from_secs(6), deliver(&url, msg, id, metadata)).await {
                let mut accepted = self.accepted.lock().unwrap();
                if accepted.len() > 5000 { accepted.clear(); }
                let targets = accepted.entry(id.to_owned()).or_default();
                if !targets.contains(&url) { targets.push(url); }
                if let Some(entry) = self.outbox.lock().unwrap().get_mut(id) { entry.accepted_somewhere = true; }
            }
        });
        let _ = timeout(Duration::from_secs(20), deliveries).await;
    }

    async fn inboxes(&self, people: BTreeSet<String>, extra: &mut Urls) {
        let mut missing = Vec::new();
        // nostrdb keeps the latest verified replaceable events across launches.
        for person in people {
            if let Some(list) = self.store.relay_metadata(&person) {
                extra.extend(destinations(&list, "read"));
            } else {
                missing.push(person);
            }
        }
        if missing.is_empty() { return; }
        let filters: Vec<_> = missing.chunks(300).map(|authors| {
            serde_json::json!({"authors": authors, "kinds":[10002], "limit":authors.len()}).to_string()
        }).collect();
        let (count, _) = self.query(&filters, Duration::from_secs(3)).await;
        if count == 0 { return; }
        // EOSE may beat the asynchronous database writer.
        for _ in 0..20 {
            missing.retain(|pk| {
                let Some(list) = self.store.relay_metadata(pk) else { return true };
                extra.extend(destinations(&list, "read"));
                false
            });
            if missing.is_empty() { break; }
            sleep(Duration::from_millis(20)).await;
        }
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private() || ip.is_link_local() || ip.is_loopback() || ip.is_documentation()
                || a == 0 || a >= 224 || (a == 100 && (64..128).contains(&b))
                || (a == 198 && matches!(b, 18 | 19)) || (a == 192 && ((b == 0 && c == 0) || (b == 88 && c == 99))))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a) && a != 0x2002 && !(a == 0x2001 && (b < 0x200 || b == 0xdb8)) && (a & 0xfff0 != 0x3ff0)
        }
    }
}

// Relay addresses are supplied by strangers. Pin the checked address for TCP,
// use the original hostname for TLS, and never follow redirects.
async fn deliver(url: &str, msg: &str, id: &str, metadata: Option<&str>) -> Option<()> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.trim_matches(['[', ']']);
    let local_test = cfg!(test) && host == "127.0.0.1" && u.scheme() == "ws";
    if (!local_test && u.scheme() != "wss") || !u.username().is_empty() || u.password().is_some() { return None; }
    let addresses: Vec<_> = lookup_host((host, u.port_or_known_default()?)).await.ok()?
        .filter(|a| local_test || public_ip(a.ip())).take(8).collect();
    let tcp = TcpStream::connect(addresses.as_slice()).await.ok()?;
    let tls = Connector::Rustls(crate::tls::client_config());
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(16384)).max_frame_size(Some(16384));
    let (mut ws, _) = client_async_tls_with_config(url, tcp, Some(config), Some(tls)).await.ok()?;
    ws.send(Message::text(msg.to_owned())).await.ok()?;
    if let Some(list) = metadata { ws.send(Message::text(list.to_owned())).await.ok()?; }
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(text) = frame {
            if let Ok(reply) = serde_json::from_str::<serde_json::Value>(&text) {
                if reply[0] == "OK" && reply[1] == id {
                    let _ = ws.close(None).await;
                    return (reply[2] == true || reply[3].as_str().is_some_and(|s| s.starts_with("duplicate:"))).then_some(());
                }
            }
        }
    }
    None
}
