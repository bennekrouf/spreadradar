//! `spreadradar mcp` — the market, served to an MCP client over stdio.
//!
//! No window: the same market and scanner the app runs (`spread_core::run`,
//! `scanner::run`), started here for as long as the client keeps the server
//! open, and read from tool calls instead of painted. The watchlist is the
//! app's own `watchlist.json`; an asset added or removed here is followed or
//! dropped by an open app within a couple of seconds, and the other way round
//! (`Market::reload_if_changed`). The free version's limit applies here too.
//!
//! Trading is not here. A swap spends from the app's hot wallet, and the app
//! is where its dry run, its confirmation and its limits are in front of the
//! person who owns that wallet.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use desktop_kit::mcp::Server;
use serde_json::{json, Value};
use spread_core::jupiter::JupiterApi;
use spread_core::market::normalize_symbol;
use spread_core::model::{ConnState, EventKind};
use spread_core::scanner::{ScanSnapshot, NEW_WITHIN_DAYS};
use spread_core::trade::TradeConfig;
use spread_core::{EngineConfig, MarketCmd, MarketSnapshot};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::licence::{self, StatusExt};

/// How long a call waits for quotes to arrive after the server starts, or
/// after an asset is selected.
const WARM_UP: Duration = Duration::from_secs(8);
/// Adding an asset looks it up on Jupiter, which shares a rate budget.
const ADD_WAIT: Duration = Duration::from_secs(30);
/// The first scan of every exchange's listings takes a while.
const SCAN_WAIT: Duration = Duration::from_secs(90);

const INSTRUCTIONS: &str = "SpreadRadar follows crypto assets on Binance, Bybit, OKX, MEXC, Gate and \
Jupiter (Solana) at once, all quoted in USDT, and scans for tokens Gate or MEXC listed recently that \
Binance spot doesn't list. Prices come from public market data. An edge on screen is not a profit: \
transfers, withdrawal fees, slippage and the price moving all eat into it. Say so, and never present \
this as financial advice. Trading is not available here; it stays in the app. \
Before calling these tools, read the spreadradar skill if one is available: it has the confirmation \
rules, defaults and report layouts that these instructions leave out.";

/// What the client is told: the plumbing is desktop-kit's, the tools are below.
const SERVER: Server = Server {
    name: "spreadradar",
    version: env!("CARGO_PKG_VERSION"),
    instructions: INSTRUCTIONS,
    tools,
    library: false,
};

/// The running market and scanner, and the way to steer the market.
struct Live {
    market: watch::Receiver<MarketSnapshot>,
    scan: watch::Receiver<ScanSnapshot>,
    cmds: mpsc::Sender<MarketCmd>,
}

pub fn serve() {
    // The log goes to stderr: stdout is the protocol.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("spreadradar mcp: could not start: {e}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async {
        // Every Claude session spawns its own server and most never call a
        // tool, or call it once and then sit open for days. So the feeds
        // start on the first call and stop after `idle()` without one:
        // otherwise each session holds a dozen exchange sockets open and
        // polls them for as long as it lives.
        let state = Arc::new(Mutex::new(State {
            feeds: None,
            in_flight: 0,
            last_used: Instant::now(),
        }));
        tokio::spawn(reap(state.clone(), idle()));
        let state = &state;
        SERVER
            .serve_async(|c| async move {
                let (live, _busy) = Busy::enter(state);
                call(&live, &c.name, &c.args).await
            })
            .await;
    });
    // The feeds' sockets don't need a graceful goodbye.
    runtime.shutdown_background();
}

/// The market and the scanner while they run, and the tasks to stop them by.
struct Feeds {
    live: Arc<Live>,
    market: JoinHandle<()>,
    scanner: JoinHandle<()>,
}

impl Feeds {
    /// Starts the market and the scanner (`WARM_UP` and `SCAN_WAIT` cover the
    /// first call's wait for quotes).
    fn start() -> Feeds {
        let (trade_cfg, _notices) = TradeConfig::load();
        let jupiter = JupiterApi::new(trade_cfg.jupiter_api_key, trade_cfg.jupiter_rpm);
        let cfg = EngineConfig {
            poll_every: jupiter.feed_poll_every(),
            ..EngineConfig::default()
        };
        let (market_tx, market) = watch::channel(MarketSnapshot::default());
        let (scan_tx, scan) = watch::channel(ScanSnapshot::default());
        let (cmds, cmd_rx) = mpsc::channel::<MarketCmd>(16);
        let market_task = tokio::spawn(spread_core::run(cfg, jupiter, cmd_rx, market_tx));
        let scanner = tokio::spawn(spread_core::scanner::run(scan_tx));
        // The channel is new and empty: this never waits.
        let _ = cmds.try_send(MarketCmd::SetLimit(licence::current().asset_limit()));
        Feeds {
            live: Arc::new(Live { market, scan, cmds }),
            market: market_task,
            scanner,
        }
    }

    /// Stopping the market drops the watchlist it feeds the exchanges, and
    /// each exchange's feed returns when it sees that, closing its socket.
    fn stop(self) {
        self.market.abort();
        self.scanner.abort();
    }
}

struct State {
    feeds: Option<Feeds>,
    /// Calls still running: a long `watch_secs` is not idle time.
    in_flight: usize,
    last_used: Instant,
}

/// Idle time after which the feeds stop, 15 minutes unless
/// `SPREADRADAR_MCP_IDLE_SECS` says otherwise.
fn idle() -> Duration {
    std::env::var("SPREADRADAR_MCP_IDLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(Duration::from_secs(15 * 60), Duration::from_secs)
}

/// One call in progress: starts the feeds if they are stopped, and holds off
/// the reaper until the call is done.
struct Busy<'a>(&'a Mutex<State>);

impl<'a> Busy<'a> {
    fn enter(state: &'a Mutex<State>) -> (Arc<Live>, Busy<'a>) {
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        if s.feeds.is_none() {
            tracing::info!("starting the market feeds");
        }
        let live = s.feeds.get_or_insert_with(Feeds::start).live.clone();
        s.in_flight += 1;
        (live, Busy(state))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.in_flight -= 1;
        s.last_used = Instant::now();
    }
}

/// Stops the feeds once no call has come for `idle`; the next call starts them
/// again.
async fn reap(state: Arc<Mutex<State>>, idle: Duration) {
    let mut tick =
        tokio::time::interval((idle / 4).clamp(Duration::from_secs(1), Duration::from_secs(60)));
    loop {
        tick.tick().await;
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        if s.in_flight == 0 && s.last_used.elapsed() >= idle {
            if let Some(feeds) = s.feeds.take() {
                tracing::info!("no call for {idle:?}: stopping the market feeds");
                feeds.stop();
            }
        }
    }
}

fn tools() -> Value {
    let symbol = json!({ "type": "string", "description": "Ticker, e.g. SOL or $WIF." });
    json!([
        {
            "name": "watchlist",
            "description": "Every followed asset: median price across venues, best gross cross-venue \
                            edge right now in bps, how many venues quote it fresh, its Solana token \
                            on Jupiter and where Gate stands on listing it. Also the assets locked by \
                            the free version's limit.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "asset",
            "description": "One followed asset in detail: each venue's bid, ask, spread, deviation \
                            from the median and lag; every buy-on-one, sell-on-another route in bps, \
                            gross and net of taker fees, with the best seen; which venue follows \
                            which and by how many ms; and recent events.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "symbol": symbol,
                    "watch_secs": {
                        "type": "integer", "minimum": 0, "maximum": 120,
                        "description": "Watch this long before answering, to collect price moves for lead/lag and the best edges: lead/lag needs prices to move. Default 0.",
                    },
                },
                "required": ["symbol"],
            },
        },
        {
            "name": "add_asset",
            "description": "Adds an asset to the watchlist, looking up its Solana token on Jupiter. \
                            The free version follows 3 assets.",
            "inputSchema": { "type": "object", "properties": { "symbol": symbol }, "required": ["symbol"] },
        },
        {
            "name": "remove_asset",
            "description": "Removes an asset from the watchlist, in the app too. Ask the user first.",
            "inputSchema": { "type": "object", "properties": { "symbol": symbol }, "required": ["symbol"] },
        },
        {
            "name": "new_listings",
            "description": format!(
                "Tokens Gate or MEXC listed against USDT in the last {NEW_WITHIN_DAYS} days, or have \
                 scheduled, that Binance spot doesn't list: where each trades, its volume, spread and \
                 24 h change, the best edge between exchanges, market cap and holders, whether Binance \
                 already follows it through futures or Alpha, and the signals behind its score (+ raised it, - lowered it). Best \
                 score first. The first scan after start takes up to a minute or two."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Default 20." },
                    "min_score": { "type": "integer", "description": "Only tokens scored at least this." },
                    "fresh_only": { "type": "boolean", "description": "Only tokens that appeared since the first scan after the feeds last started (they stop after 15 minutes without a call)." },
                },
            },
        },
    ])
}

async fn call(live: &Live, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "watchlist" => Ok(watchlist(live).await),
        "asset" => asset(live, args).await,
        "add_asset" => add(live, args).await,
        "remove_asset" => remove(live, args).await,
        "new_listings" => new_listings(live, args).await,
        _ => Err(format!("no tool {name}")),
    }
}

fn symbol(args: &Value) -> Result<String, String> {
    normalize_symbol(args["symbol"].as_str().unwrap_or(""))
}

/// The latest market snapshot once `ready` holds, or the latest anyway after
/// `within`.
async fn market_when(
    live: &Live,
    within: Duration,
    ready: impl Fn(&MarketSnapshot) -> bool,
) -> MarketSnapshot {
    let until = Instant::now() + within;
    let mut rx = live.market.clone();
    loop {
        let m = rx.borrow_and_update().clone();
        if ready(&m) || Instant::now() >= until {
            return m;
        }
        let _ = tokio::time::timeout(until - Instant::now(), rx.changed()).await;
    }
}

/// At least half the venues that list an asset have quoted it: enough for a
/// median and a route. One venue alone (often Jupiter, polled first) is not.
fn warm(fresh: usize, listed: usize) -> bool {
    fresh >= 2 && fresh * 2 >= listed
}

fn round(v: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (v * f).round() / f
}

fn opt(v: Option<f64>, places: i32) -> Value {
    v.map_or(Value::Null, |v| json!(round(v, places)))
}

async fn watchlist(live: &Live) -> Value {
    // Right after the server starts, give every venue a moment to connect.
    let m = market_when(live, WARM_UP, |m| {
        !m.assets.is_empty()
            && m.assets
                .iter()
                .all(|a| warm(a.fresh, a.listed) && a.mid.is_some())
    })
    .await;
    let assets: Vec<Value> = m
        .assets
        .iter()
        .map(|a| {
            json!({
                "symbol": a.symbol,
                "price_usdt": a.mid,
                "best_gross_bps": opt(a.best_gross_bps, 2),
                "venues_fresh": a.fresh,
                "venues_listing": a.listed,
                "jupiter_token": a.jupiter.as_ref().map(|t| json!({ "name": t.name, "mint": t.mint })),
                "gate": a.gate.map(|g| g.describe()),
            })
        })
        .collect();
    let mut v = json!({ "assets": assets, "locked": m.locked });
    if let Some(n) = m.limit {
        v["limit"] = json!(format!(
            "The free version follows {n} assets; locked ones stay in the list unfollowed. \
             SpreadRadar Pro follows any number: {}",
            licence::buy_url()
        ));
    }
    v
}

async fn asset(live: &Live, args: &Value) -> Result<Value, String> {
    let symbol = symbol(args)?;
    let now = live.market.borrow().clone();
    if now.locked.contains(&symbol) {
        return Err(format!(
            "{symbol} is locked: the free version follows {} assets. Remove another to follow it, or get SpreadRadar Pro.",
            now.limit.unwrap_or_default()
        ));
    }
    if !now.assets.is_empty() && !now.assets.iter().any(|a| a.symbol == symbol) {
        return Err(format!(
            "{symbol} is not in the watchlist: add it with add_asset"
        ));
    }
    live.cmds
        .send(MarketCmd::Select(symbol.clone()))
        .await
        .map_err(|_| "the market stopped".to_string())?;
    let selected = |m: &MarketSnapshot| m.selected.as_deref() == Some(symbol.as_str());
    let m = market_when(live, WARM_UP, |m| {
        let listing = m.detail.venues.iter().filter(|v| !v.unlisted);
        let fresh = listing.clone().filter(|v| !v.stale).count();
        selected(m) && warm(fresh, listing.count())
    })
    .await;
    if !selected(&m) {
        return Err(format!(
            "{symbol} is not in the watchlist: add it with add_asset"
        ));
    }
    let watch_secs = args["watch_secs"].as_u64().unwrap_or(0).min(120);
    let m = if watch_secs > 0 {
        tokio::time::sleep(Duration::from_secs(watch_secs)).await;
        live.market.borrow().clone()
    } else {
        m
    };
    let d = &m.detail;
    let venues: Vec<Value> = d
        .venues
        .iter()
        .map(|v| {
            json!({
                "venue": v.venue.name(),
                "connection": match v.conn {
                    ConnState::Connecting => "connecting",
                    ConnState::Connected => "connected",
                    ConnState::Disconnected => "disconnected",
                },
                "bid": v.bid,
                "ask": v.ask,
                "spread_bps": opt(v.spread_bps, 2),
                "vs_median_bps": opt(v.dev_bps, 2),
                "lag_ms": opt(v.lag_ms, 0),
                "network_ms": opt(v.net_latency_ms, 0),
                "taker_fee_bps": v.fee_bps,
                "quotes_per_sec": v.rate,
                "stale": v.stale,
                "not_listed": v.unlisted,
            })
        })
        .collect();
    let routes: Vec<Value> = d
        .routes
        .iter()
        .take(10)
        .map(|r| {
            json!({
                "buy_on": r.buy.name(),
                "sell_on": r.sell.name(),
                "gross_bps": round(r.gross_bps, 2),
                "net_bps": round(r.net_bps, 2),
                "best_gross_bps_seen": round(r.best_gross_bps, 2),
            })
        })
        .collect();
    let lag: Vec<Value> = d
        .lag_pairs
        .iter()
        .map(|p| {
            json!({
                "leader": p.leader.name(),
                "follower": p.follower.name(),
                "median_delay_ms": round(p.median_ms, 0),
                "moves_matched": p.samples,
                "reliable": p.reliable,
            })
        })
        .collect();
    let events: Vec<Value> = d
        .events
        .iter()
        .take(20)
        .map(|e| {
            let kind = match e.kind {
                EventKind::Opportunity => "edge",
                EventKind::Stale => "stale",
                EventKind::Connection => "connection",
                EventKind::Listing => "listing",
            };
            json!({ "at": e.at, "kind": kind, "text": e.text })
        })
        .collect();
    let summary = m.assets.iter().find(|a| a.symbol == symbol);
    Ok(json!({
        "symbol": symbol,
        "price_usdt": summary.and_then(|a| a.mid),
        "jupiter_token": summary.and_then(|a| a.jupiter.as_ref()).map(|t| json!({ "name": t.name, "mint": t.mint })),
        "gate": summary.and_then(|a| a.gate).map(|g| g.describe()),
        "venues": venues,
        "routes": routes,
        "lead_lag": lag,
        "moves_measured": d.lag_samples,
        "events": events,
    }))
}

async fn add(live: &Live, args: &Value) -> Result<Value, String> {
    let symbol = symbol(args)?;
    let before = live.market.borrow().notice.clone();
    live.cmds
        .send(MarketCmd::Add(symbol.clone()))
        .await
        .map_err(|_| "the market stopped".to_string())?;
    // Done when the asset is followed, or the market said why not.
    let m = market_when(live, ADD_WAIT, |m| {
        m.adding.is_none()
            && (m.assets.iter().any(|a| a.symbol == symbol)
                || (m.notice.is_some() && m.notice != before))
    })
    .await;
    let followed = m.assets.iter().find(|a| a.symbol == symbol);
    match (followed, m.notice) {
        (Some(a), notice) => Ok(json!({
            "added": symbol,
            "jupiter_token": a.jupiter.as_ref().map(|t| t.name.clone()),
            "note": notice,
        })),
        (None, Some(notice)) => Err(notice),
        (None, None) if m.adding.is_some() => Err(format!(
            "{symbol} is still being looked up on Jupiter; check the watchlist in a moment"
        )),
        (None, None) => Err(format!("{symbol} was not added")),
    }
}

async fn remove(live: &Live, args: &Value) -> Result<Value, String> {
    let symbol = symbol(args)?;
    let now = live.market.borrow().clone();
    if !now.assets.iter().any(|a| a.symbol == symbol) && !now.locked.contains(&symbol) {
        return Err(format!("{symbol} is not in the watchlist"));
    }
    live.cmds
        .send(MarketCmd::Remove(symbol.clone()))
        .await
        .map_err(|_| "the market stopped".to_string())?;
    let m = market_when(live, Duration::from_secs(3), |m| {
        !m.assets.iter().any(|a| a.symbol == symbol) && !m.locked.contains(&symbol)
    })
    .await;
    let left: Vec<&str> = m.assets.iter().map(|a| a.symbol.as_str()).collect();
    Ok(json!({ "removed": symbol, "watchlist": left, "locked": m.locked }))
}

async fn new_listings(live: &Live, args: &Value) -> Result<Value, String> {
    let until = Instant::now() + SCAN_WAIT;
    let mut rx = live.scan.clone();
    let s = loop {
        let s = rx.borrow_and_update().clone();
        if s.last_scan.is_some() || Instant::now() >= until {
            break s;
        }
        let _ = tokio::time::timeout(until - Instant::now(), rx.changed()).await;
    };
    if s.last_scan.is_none() {
        return Err(format!(
            "The first scan hasn't finished yet{}. Try again in a minute.",
            s.progress.map(|p| format!(" ({p})")).unwrap_or_default()
        ));
    }
    let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
    let min_score = args["min_score"].as_i64();
    let fresh_only = args["fresh_only"].as_bool().unwrap_or(false);
    let rows: Vec<Value> = s
        .rows
        .iter()
        .filter(|r| min_score.is_none_or(|m| i64::from(r.score) >= m))
        .filter(|r| !fresh_only || r.fresh)
        .take(limit)
        .map(|r| {
            let venues: Vec<Value> = r
                .venues
                .iter()
                .map(|q| {
                    json!({
                        "exchange": q.exchange.name(),
                        "volume_usd": opt(q.volume_usd, 0),
                        "spread_bps": opt(q.spread_bps, 1),
                    })
                })
                .collect();
            json!({
                "symbol": r.symbol,
                "name": r.name,
                "listed": r.listed_date,
                "age": r.age,
                "trades_on": venues,
                "volume_usd": round(r.volume_usd, 0),
                "change_24h_pct": opt(r.change_pct, 2),
                "spread_bps": opt(r.spread_bps, 1),
                "best_edge": r.edge.as_ref().map(|e| json!({
                    "route": e.route(),
                    "gross_bps": round(e.gross_bps, 1),
                    "net_bps": round(e.net_bps, 1),
                    "open": e.open(),
                    "suspect": e.suspect(),
                    "blocked": e.blocked,
                })),
                "market_cap_usd": opt(r.market_cap, 0),
                "holders": r.holders,
                "binance_futures": r.binance_futures,
                "binance_alpha": r.binance_alpha,
                // "+" for a reason the score went up, "-" for one it went down.
                "signals": r.signals.iter().map(|g| format!("{}{}", if g.good { '+' } else { '-' }, g.text)).collect::<Vec<_>>(),
                "score": r.score,
                "new_since_start": r.fresh,
            })
        })
        .collect();
    let mut v = json!({ "last_scan": s.last_scan, "tokens": s.rows.len(), "shown": rows });
    if !s.errors.is_empty() {
        v["sources_failed"] = json!(s.errors);
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_tool_has_a_unique_name_and_an_object_schema() {
        let tools = tools();
        let tools = tools.as_array().unwrap();
        let names: HashSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names.len(), tools.len());
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object", "{}", t["name"]);
            for required in t["inputSchema"]["required"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let key = required.as_str().unwrap();
                assert!(
                    t["inputSchema"]["properties"].get(key).is_some(),
                    "{} requires {key} but does not describe it",
                    t["name"]
                );
            }
        }
    }

    #[test]
    fn one_venue_quoting_is_not_a_warm_market() {
        assert!(!warm(1, 6));
        assert!(!warm(2, 6));
        assert!(warm(3, 6));
        assert!(warm(2, 2));
        assert!(!warm(1, 1), "a median needs two");
    }

    #[test]
    fn numbers_are_rounded_for_reading() {
        assert_eq!(round(1.23456, 2), 1.23);
        assert_eq!(opt(Some(-0.456), 1), json!(-0.5));
        assert_eq!(opt(None, 1), Value::Null);
    }
}
