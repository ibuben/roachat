//! Public MQTT broker transport (live push, no storage).
//! TLS only. Topic: the bare drop id (40 hex chars), payload: raw envelope, QoS 1,
//! not retained. Nothing Roachat-specific in the client id or topics.

use super::{Command, Ctx, Handle, Incoming};
use crate::envelope::ENVELOPE_SIZE;
use rand::{rngs::OsRng, Rng};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, SubscribeFilter, TlsConfiguration, Transport};
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// How long a publish waits for the broker connection (the node gives up at 15 s).
const QUEUE_WAIT: Duration = Duration::from_secs(12);

/// rustls config with the bundled Mozilla roots (no OS store: works on Android too).
fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    })
    .clone()
}

/// Random client id: 23 alphanumerics, the MQTT 3.1.1 maximum, no fixed prefix.
fn client_id() -> String {
    const ABC: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    (0..23).map(|_| ABC[OsRng.gen_range(0..ABC.len())] as char).collect()
}

pub fn spawn(host: &str, port: u16, ctx: Ctx) -> Handle {
    spawn_kind(host, port, "mqtt", ctx)
}

/// `kind`: "mqtt" for the public pool, `ANCHOR_MQTT` for a user's anchor broker.
pub fn spawn_kind(host: &str, port: u16, kind: &str, ctx: Ctx) -> Handle {
    let (tx, rx) = mpsc::channel(256);
    let name = format!("mqtt:{host}");
    tokio::spawn(run(host.to_string(), port, name.clone(), rx, ctx));
    Handle {
        name,
        kind: kind.into(),
        tx,
    }
}

async fn run(host: String, port: u16, name: String, mut rx: mpsc::Receiver<Command>, ctx: Ctx) {
    let mut opts = MqttOptions::new(client_id(), host, port);
    opts.set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(tls_config())));
    opts.set_keep_alive(Duration::from_secs(30));
    opts.set_clean_session(true);
    opts.set_max_packet_size(16 * 1024, 16 * 1024);
    let (client, mut eventloop) = AsyncClient::new(opts, 256);

    let mut watch: HashSet<String> = HashSet::new();
    let mut connected = false;
    let mut backoff = 2u64;
    // Publishes that arrived while not connected (e.g. right after start): sent on
    // ConnAck, failed after QUEUE_WAIT so the node can retry elsewhere.
    let mut queued: Vec<(String, Vec<u8>, oneshot::Sender<bool>, Instant)> = Vec::new();
    let mut expire = tokio::time::interval(Duration::from_secs(1));
    ctx.report(&name, "mqtt", false, "connecting");

    loop {
        tokio::select! {
            _ = expire.tick(), if !queued.is_empty() => {
                let now = Instant::now();
                let (stale, keep): (Vec<_>, Vec<_>) = queued.into_iter().partition(|q| now >= q.3);
                queued = keep;
                for (_, _, done, _) in stale {
                    let _ = done.send(false);
                }
            }
            cmd = rx.recv() => match cmd {
                None => return,
                Some(Command::Publish { drop, envelope, done, .. }) => {
                    if connected {
                        let ok = client.try_publish(drop, QoS::AtLeastOnce, false, envelope).is_ok();
                        let _ = done.send(ok);
                    } else {
                        queued.push((drop, envelope, done, Instant::now() + QUEUE_WAIT));
                    }
                }
                Some(Command::Direct { done, .. }) => {
                    let _ = done.send(false);
                }
                Some(Command::Anchors(_)) => {}
                Some(Command::Blob { done, .. }) => { let _ = done.send(None); }
                Some(Command::Watch { live, .. }) => {
                    let new: HashSet<String> = live.into_iter().collect();
                    if connected {
                        let added: Vec<SubscribeFilter> = new
                            .difference(&watch)
                            .map(|d| SubscribeFilter::new(d.clone(), QoS::AtLeastOnce))
                            .collect();
                        if !added.is_empty() {
                            let _ = client.try_subscribe_many(added);
                        }
                        for d in watch.difference(&new) {
                            let _ = client.try_unsubscribe(d.as_str());
                        }
                    }
                    watch = new;
                }
            },
            ev = eventloop.poll() => match ev {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    connected = true;
                    backoff = 2;
                    ctx.report(&name, "mqtt", true, "connected");
                    for (drop, envelope, done, _) in queued.drain(..) {
                        let ok = client.try_publish(drop, QoS::AtLeastOnce, false, envelope).is_ok();
                        let _ = done.send(ok);
                    }
                    let all: Vec<SubscribeFilter> = watch
                        .iter()
                        .map(|d| SubscribeFilter::new(d.clone(), QoS::AtLeastOnce))
                        .collect();
                    if !all.is_empty() {
                        let _ = client.try_subscribe_many(all);
                    }
                }
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    if watch.contains(&p.topic) {
                        let drop = &p.topic;
                        if p.payload.len() == ENVELOPE_SIZE {
                            let _ = ctx.incoming.send(Incoming {
                                transport: name.clone(),
                                drop: drop.to_string(),
                                envelope: p.payload.to_vec(),
                                hint: None,
                            }).await;
                        }
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    connected = false;
                    ctx.report(&name, "mqtt", false, e.to_string());
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(120);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANDIDATES: &[(&str, u16)] = &[
        ("broker.hivemq.com", 8883), ("broker.emqx.io", 8883), ("test.mosquitto.org", 8886),
        ("mqtt.eclipseprojects.io", 8883), ("broker-cn.emqx.io", 8883),
        ("broker.mqttdashboard.com", 8883), ("broker.mqtt-dashboard.com", 8883),
        ("public.mqtthq.com", 8883), ("mqtt.fluux.io", 8883), ("broker.mqtt.cool", 8883),
        ("public-mqtt-broker.bevywise.com", 8883), ("mqtt.iotserver.uz", 8883),
        ("broker.losant.com", 8883), ("mqtt.dioty.co", 8883), ("broker.shiftr.io", 8883),
        ("mqtt.janhendrik.de", 8883), ("iot.coreflux.cloud", 8883), ("broker.itdata.nu", 8883),
        ("mqtt.devbit.be", 8883), ("test.mosquitto.org", 8883),
    ];

    /// Connect over TLS, subscribe, publish an envelope, receive it back.
    async fn probe(host: &str, port: u16) -> Result<Duration, String> {
        let t0 = std::time::Instant::now();
        let mut opts = MqttOptions::new(client_id(), host, port);
        opts.set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(tls_config())));
        opts.set_keep_alive(Duration::from_secs(30));
        opts.set_max_packet_size(16 * 1024, 16 * 1024);
        let (client, mut ev) = AsyncClient::new(opts, 16);
        let mut rnd = [0u8; 20];
        OsRng.fill(&mut rnd);
        let topic = hex::encode(rnd);
        let run = async {
            loop {
                match ev.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        client.subscribe(&topic, QoS::AtLeastOnce).await.map_err(|e| e.to_string())?;
                    }
                    Ok(Event::Incoming(Packet::SubAck(_))) => {
                        client
                            .publish(&topic, QoS::AtLeastOnce, false, vec![7u8; ENVELOPE_SIZE])
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(Event::Incoming(Packet::Publish(p))) if p.topic == topic => {
                        return if p.payload.len() == ENVELOPE_SIZE { Ok(t0.elapsed()) } else { Err("bad payload".into()) };
                    }
                    Ok(_) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), run).await.map_err(|_| "timeout".to_string())?
    }

    /// `cargo test -p roachat-core -- --ignored probe_brokers --nocapture`
    #[tokio::test]
    #[ignore = "network: probes public MQTT brokers"]
    async fn probe_brokers_live() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let res = futures_util::future::join_all(CANDIDATES.iter().map(|(h, p)| async move { (h, p, probe(h, *p).await) })).await;
        for (h, p, r) in &res {
            match r {
                Ok(d) => println!("OK   {h}:{p} {} ms", d.as_millis()),
                Err(e) => println!("FAIL {h}:{p} {e}"),
            }
        }
    }
}
