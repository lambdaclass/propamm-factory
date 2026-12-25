//! Gate spot WebSocket v4: the `spot.book_ticker` channel, one frame per best bid/ask
//! change, with an application-level `spot.ping`. Markets are `ETH_USDC`.
//!
//! The channel sends nothing on subscribe, only the next change, so the book as it stands
//! is read once per connection from the REST `spot/tickers` on the same host.

use std::time::SystemTime;

use eyre::{Result, eyre};
use serde::Deserialize;
use serde_json::json;

use crate::venue::{Connection, Keepalive, Quote};
use crate::venues::{epoch_ms, unwrap_alias};

pub const DEFAULT_ENDPOINT: &str = "wss://api.gateio.ws/ws/v4/";

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Gate's ping carries the current time, so it is built when sent rather than once per
/// connection: a stale timestamp is not documented as refused, but there is no reason
/// to find out on a long-lived socket.
fn ping() -> String {
    json!({ "time": now_secs(), "channel": "spot.ping" }).to_string()
}

pub fn connection(endpoint: &str, symbol: &str) -> Connection {
    Connection::Stream {
        url: endpoint.to_owned(),
        subscribe: vec![
            json!({
                "time": now_secs(),
                "channel": "spot.book_ticker",
                "event": "subscribe",
                "payload": [symbol],
            })
            .to_string(),
        ],
        keepalive: Keepalive::Fresh(ping),
        snapshot: snapshot_url(endpoint, symbol),
    }
}

/// The REST ticker for `symbol` on the host the socket is dialled at: `wss://host/ws/v4/`
/// is `https://host/api/v4/spot/tickers`. Kept to the configured host so an endpoint
/// override (a mock, a regional host) moves both. `None` for an endpoint that is not a
/// URL, which the dial refuses on its own.
fn snapshot_url(endpoint: &str, symbol: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(endpoint).ok()?;
    let scheme = match url.scheme() {
        "wss" | "https" => "https",
        "ws" | "http" => "http",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    url.set_path("/api/v4/spot/tickers");
    url.query_pairs_mut()
        .clear()
        .append_pair("currency_pair", symbol);
    Some(url.into())
}

#[derive(Deserialize)]
struct RestTicker {
    highest_bid: Option<String>,
    lowest_ask: Option<String>,
}

/// The REST `spot/tickers` body for one market: an array of one. A side the book does not
/// have comes empty and is passed on as a zero price, which the shared book check rejects
/// as one-sided.
pub fn parse_snapshot(text: &str) -> Result<Quote> {
    let tickers: Vec<RestTicker> = serde_json::from_str(text)
        .map_err(|err| eyre!(err).wrap_err("not a gate tickers answer"))?;
    let ticker = tickers
        .into_iter()
        .next()
        .ok_or_else(|| eyre!("gate tickers answered no market"))?;
    let side = |price: Option<String>| match price {
        Some(price) if !price.is_empty() => price,
        _ => "0".to_owned(),
    };
    Ok(Quote::Book {
        bid: side(ticker.highest_bid),
        ask: side(ticker.lowest_ask),
    })
}

#[derive(Deserialize)]
struct Frame {
    channel: String,
    event: Option<String>,
    error: Option<serde_json::Value>,
    result: Option<Ticker>,
}

#[derive(Deserialize)]
struct Ticker {
    b: Option<String>,
    a: Option<String>,
    /// The book's update time, in milliseconds.
    t: Option<u64>,
}

pub fn parse(text: &str) -> Result<Option<Quote>> {
    Ok(parse_stamped(text)?.map(|(quote, _)| quote))
}

/// [`parse`], with the update's `t`.
pub fn parse_stamped(text: &str) -> Result<Option<(Quote, Option<SystemTime>)>> {
    let frame: Frame =
        serde_json::from_str(text).map_err(|err| eyre!(err).wrap_err("not a gate frame"))?;
    if let Some(error) = frame.error.filter(|e| !e.is_null()) {
        return Err(eyre!("gate error on {}: {error}", frame.channel));
    }
    match (frame.channel.as_str(), frame.event.as_deref()) {
        ("spot.book_ticker", Some("update")) => match frame.result {
            Some(Ticker {
                b: Some(bid),
                a: Some(ask),
                t,
            }) => Ok(Some((Quote::Book { bid, ask }, t.map(epoch_ms)))),
            _ => Err(eyre!("book_ticker update without b/a")),
        },
        // subscribe ack, spot.pong.
        _ => Ok(None),
    }
}

pub fn expected_symbol(base: &str, quote: &str) -> String {
    format!("{}_{}", unwrap_alias(base), unwrap_alias(quote))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscribes_to_the_book_ticker() {
        let Connection::Stream {
            url,
            subscribe,
            keepalive,
            snapshot,
        } = connection(DEFAULT_ENDPOINT, "ETH_USDC")
        else {
            panic!("streams")
        };
        assert_eq!(url, DEFAULT_ENDPOINT);
        let [sub] = subscribe.as_slice() else {
            panic!("one subscribe frame")
        };
        let sub: serde_json::Value = serde_json::from_str(sub).unwrap();
        assert_eq!(sub["channel"], "spot.book_ticker");
        assert_eq!(sub["event"], "subscribe");
        assert_eq!(sub["payload"], json!(["ETH_USDC"]));
        let ping: serde_json::Value =
            serde_json::from_str(&keepalive.frame().expect("gate pings in text")).unwrap();
        assert_eq!(ping["channel"], "spot.ping");
        assert!(ping["time"].as_u64().unwrap() > 1_700_000_000);
        assert_eq!(
            snapshot.as_deref(),
            Some("https://api.gateio.ws/api/v4/spot/tickers?currency_pair=ETH_USDC")
        );
    }

    /// The snapshot follows the socket's host, so an override moves both.
    #[test]
    fn the_snapshot_is_read_from_the_sockets_host() {
        assert_eq!(
            snapshot_url("ws://127.0.0.1:9000/ws/v4/", "ETH_USDC").as_deref(),
            Some("http://127.0.0.1:9000/api/v4/spot/tickers?currency_pair=ETH_USDC")
        );
        assert_eq!(snapshot_url("not a url", "ETH_USDC"), None);
    }

    #[test]
    fn reads_the_rest_ticker_as_the_book_as_it_stands() {
        let body = r#"[{"currency_pair":"BTC_USDT","last":"19178","lowest_ask":"19179.38","highest_bid":"19177.79","base_volume":"1","quote_volume":"1"}]"#;
        assert_eq!(
            parse_snapshot(body).unwrap(),
            Quote::Book {
                bid: "19177.79".into(),
                ask: "19179.38".into()
            }
        );
        // A side the book does not have comes empty: a zero price, for the shared check.
        let one_sided =
            r#"[{"currency_pair":"BTC_USDT","lowest_ask":"","highest_bid":"19177.79"}]"#;
        assert_eq!(
            parse_snapshot(one_sided).unwrap(),
            Quote::Book {
                bid: "19177.79".into(),
                ask: "0".into()
            }
        );
        assert!(parse_snapshot("[]").is_err());
        assert!(parse_snapshot(r#"{"label":"INVALID_CURRENCY_PAIR","message":"x"}"#).is_err());
    }

    #[test]
    fn reads_an_update_and_ignores_acks_and_pongs() {
        let update = r#"{"time":1606293275,"time_ms":1606293275723,"channel":"spot.book_ticker","event":"update","result":{"t":1606293275123,"u":48733182,"s":"BTC_USDT","b":"19177.79","B":"0.0003341504","a":"19179.38","A":"0.09"}}"#;
        assert_eq!(
            parse(update).unwrap(),
            Some(Quote::Book {
                bid: "19177.79".into(),
                ask: "19179.38".into()
            })
        );
        let ack = r#"{"time":1611541000,"time_ms":1611541000001,"channel":"spot.book_ticker","event":"subscribe","error":null,"result":{"status":"success"}}"#;
        assert_eq!(parse(ack).unwrap(), None);
        let pong =
            r#"{"time":1545404023,"channel":"spot.pong","event":"","error":null,"result":null}"#;
        assert_eq!(parse(pong).unwrap(), None);
        let refused = r#"{"time":1,"channel":"spot.book_ticker","event":"subscribe","error":{"code":2,"message":"unknown currency pair"},"result":null}"#;
        assert!(
            parse(refused)
                .unwrap_err()
                .to_string()
                .contains("unknown currency pair")
        );
    }

    #[test]
    fn an_update_is_stamped_with_its_t() {
        let update = r#"{"time":1606293275,"time_ms":1606293275723,"channel":"spot.book_ticker","event":"update","result":{"t":1606293275123,"u":48733182,"s":"BTC_USDT","b":"19177.79","B":"0.0003341504","a":"19179.38","A":"0.09"}}"#;
        assert_eq!(
            parse_stamped(update).unwrap().unwrap().1,
            Some(epoch_ms(1_606_293_275_123))
        );
    }
}
