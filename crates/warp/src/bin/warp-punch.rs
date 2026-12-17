//! One peer of the WARP hole-punching experiment.
//!
//! warp-punch --role a|b --seed-file PATH [--attempts N] [--hold SECS] [--out PATH]
//!
//! Both peers run at the same time with the same seed. Each registers a fresh
//! WARP identity, brings the tunnel up in this process, and then, attempt by
//! attempt: opens a new inner socket, asks STUN for its public address, swaps
//! addresses over the encrypted MQTT channel, sweeps the other's 512-port
//! block at an agreed moment, and, if a two-way path is verified, pings over
//! it for a while. One JSON line per attempt goes to --out.

use anyhow::{Context, Result, bail};
use baleya_warp::channel::{Channel, Say};
use baleya_warp::punch::Punch;
use baleya_warp::{block_of, now_ms, register, stun, tunnel::Warp};
use std::io::Write;
use std::net::SocketAddrV4;
use std::time::{Duration, Instant};

/// Long enough for the NAT to forget the last sweep's mappings.
const COOLDOWN: Duration = Duration::from_secs(70);
const LEAD_MS: u64 = 4_000;

struct Args {
    me: u8,
    seed: Vec<u8>,
    attempts: u32,
    hold: Duration,
    out: Option<String>,
}

fn args() -> Result<Args> {
    let mut role = None;
    let mut seed_file = None;
    let mut attempts = 5;
    let mut hold = 60;
    let mut out = None;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().context("a flag is missing its value");
        match flag.as_str() {
            "--role" => role = Some(value()?),
            "--seed-file" => seed_file = Some(value()?),
            "--attempts" => attempts = value()?.parse()?,
            "--hold" => hold = value()?.parse()?,
            "--out" => out = Some(value()?),
            other => bail!("unknown flag {other}"),
        }
    }
    let me = match role.as_deref() {
        Some("a") => 0,
        Some("b") => 1,
        _ => bail!("--role must be a or b"),
    };
    let text = std::fs::read_to_string(seed_file.context("--seed-file is required")?)?;
    let seed = (0..text.trim().len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text.trim()[i..i + 2], 16))
        .collect::<Result<Vec<u8>, _>>()
        .context("the seed is not hex")?;
    if seed.len() < 16 {
        bail!("the seed is too short");
    }
    Ok(Args {
        me,
        seed,
        attempts,
        hold: Duration::from_secs(hold),
        out,
    })
}

fn say(text: impl AsRef<str>) {
    println!(
        "[{:.1}] {}",
        now_ms() as f64 / 1000.0 % 10_000.0,
        text.as_ref()
    );
}

/// Swaps public addresses for one attempt. Keeps saying hello until the other
/// side has said it heard us.
fn meet(
    channel: &mut Channel,
    warp: &mut Warp,
    attempt: u32,
    mine: SocketAddrV4,
) -> Result<SocketAddrV4> {
    let deadline = Instant::now() + Duration::from_secs(240);
    let mut peer = None;
    while Instant::now() < deadline {
        channel.say(Say::Hello {
            attempt,
            ip: *mine.ip(),
            port: mine.port(),
            heard_you: peer.is_some(),
        })?;
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            warp.pump();
            if let Some(Say::Hello {
                attempt: a,
                ip,
                port,
                heard_you,
            }) = channel.hear(Duration::from_millis(50))
                && a == attempt
            {
                peer = Some(SocketAddrV4::new(ip, port));
                if heard_you {
                    // One last hello so the other side knows we heard it too.
                    channel.say(Say::Hello {
                        attempt,
                        ip: *mine.ip(),
                        port: mine.port(),
                        heard_you: true,
                    })?;
                    return Ok(peer.unwrap());
                }
            }
        }
    }
    bail!("the other peer never answered on the channel")
}

/// Peer A picks the start time and token; peer B waits for them.
fn agree(channel: &mut Channel, warp: &mut Warp, me: u8, attempt: u32) -> Result<(u64, u64)> {
    if me == 0 {
        let (start_ms, token) = (now_ms() + LEAD_MS, rand::random());
        for _ in 0..3 {
            channel.say(Say::Go {
                attempt,
                start_ms,
                token,
            })?;
            std::thread::sleep(Duration::from_millis(200));
        }
        return Ok((start_ms, token));
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        warp.pump();
        if let Some(Say::Go {
            attempt: a,
            start_ms,
            token,
        }) = channel.hear(Duration::from_millis(50))
            && a == attempt
        {
            return Ok((start_ms, token));
        }
    }
    bail!("never heard when to start")
}

fn idle(warp: &mut Warp, wait: Duration) {
    let end = Instant::now() + wait;
    while Instant::now() < end {
        warp.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn main() -> Result<()> {
    let args = args()?;
    let name = if args.me == 0 { "A" } else { "B" };
    let mut out = match &args.out {
        Some(path) => Some(std::fs::File::create(path)?),
        None => None,
    };
    say(format!("peer {name}: registering a fresh WARP identity"));
    let identity = register::register()?;
    say(format!(
        "registered: inner address {}, endpoint {}",
        identity.address, identity.endpoint
    ));
    let mut warp = Warp::connect(&identity)?;
    say("WireGuard handshake with WARP done");
    let mut channel = Channel::open(&args.seed, args.me)?;
    say("MQTT channel open");

    let mut connected = 0;
    for attempt in 1..=args.attempts {
        say(format!("=== attempt {attempt}/{} ===", args.attempts));
        let local = warp.rebind();
        let mine = stun::public_address(&mut warp)?;
        say(format!(
            "inner port {local} appears as {mine} (block {}-{})",
            block_of(mine.port()),
            block_of(mine.port()) + 511
        ));
        let peer = meet(&mut channel, &mut warp, attempt, mine)?;
        say(format!(
            "peer is at {peer} (block {}-{})",
            block_of(peer.port()),
            block_of(peer.port()) + 511
        ));
        let (start_ms, token) = agree(&mut channel, &mut warp, args.me, attempt)?;
        say(format!(
            "sweeping in {} ms",
            start_ms.saturating_sub(now_ms())
        ));
        let mut punch = Punch {
            warp: &mut warp,
            me: args.me,
            token,
            peer_ip: *peer.ip(),
            peer_block: block_of(peer.port()),
        };
        let sweep = punch.sweep(start_ms, 3, Duration::from_secs(6));
        say(format!(
            "sweep: sent {} probes, received {} from {} distinct ports",
            sweep.probes_sent, sweep.probes_received, sweep.ports_heard_from
        ));
        let mut line = serde_json::json!({
            "attempt": attempt,
            "peer": name,
            "mine": mine.to_string(),
            "peer_addr": peer.to_string(),
            "probes_sent": sweep.probes_sent,
            "probes_received": sweep.probes_received,
            "ports_heard_from": sweep.ports_heard_from,
            "connected": sweep.path.is_some(),
            "ms_to_connect": sweep.ms_to_connect,
        });
        if let Some(path) = sweep.path {
            connected += 1;
            say(format!(
                "CONNECTED in {} ms: peer {} <-> our public port {}",
                sweep.ms_to_connect.unwrap_or(0),
                path.peer,
                path.mine
            ));
            let (pings, pongs, mut rtts) = punch.hold(path, args.hold);
            rtts.sort_by(f64::total_cmp);
            let median = rtts.get(rtts.len() / 2).copied();
            say(format!(
                "held {} s: {pongs}/{pings} pings answered, rtt min {:?} median {:?} max {:?} ms",
                args.hold.as_secs(),
                rtts.first(),
                median,
                rtts.last()
            ));
            line["path_peer"] = path.peer.to_string().into();
            line["path_mine"] = path.mine.into();
            line["pings"] = pings.into();
            line["pongs"] = pongs.into();
            line["rtt_min_ms"] = rtts.first().copied().into();
            line["rtt_median_ms"] = median.into();
            line["rtt_max_ms"] = rtts.last().copied().into();
        } else {
            say("no verified path");
        }
        let _ = channel.say(Say::Done {
            attempt,
            connected: sweep.path.is_some(),
        });
        if let Some(f) = out.as_mut() {
            writeln!(f, "{line}")?;
        }
        if attempt < args.attempts {
            say(format!(
                "waiting {} s for the NAT to forget",
                COOLDOWN.as_secs()
            ));
            idle(&mut warp, COOLDOWN);
        }
    }
    say(format!(
        "SUMMARY peer {name}: connected in {connected} of {} attempts (tunnel errors: {})",
        args.attempts, warp.dropped
    ));
    Ok(())
}
