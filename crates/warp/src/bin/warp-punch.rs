//! One peer of the WARP hole-punching experiment.
//!
//! warp-punch --role a|b|solo --seed-file PATH [--attempts N] [--hold SECS] [--out PATH]
//!
//! Roles a and b run at the same time with the same seed. Each registers a fresh
//! WARP identity, brings the tunnel up in this process, and then, attempt by
//! attempt: opens a new inner socket, asks STUN for its public address, swaps
//! addresses over the encrypted MQTT channel, sweeps the other's 512-port
//! block at an agreed moment, and, if a two-way path is verified, pings over
//! it for a while. One JSON line per attempt goes to --out.
//!
//! Before anything else, each role registers identities until it finds a
//! stable one (see `stable_identity`).
//!
//! Role solo is the control. It copies the phone script that first worked:
//! one identity, two inner sockets, each sweeping the public block they
//! share. It needs no channel and ignores the seed.

use anyhow::{Context, Result, bail};
use baleya_warp::channel::{Channel, Say};
use baleya_warp::punch::{Agent, Punch, Sweep};
use baleya_warp::{block_of, now_ms, register, stun, tunnel::Warp};
use std::io::Write;
use std::net::SocketAddrV4;
use std::time::{Duration, Instant};

/// Long enough for the NAT to forget the last sweep's mappings.
const COOLDOWN: Duration = Duration::from_secs(70);
const LEAD_MS: u64 = 4_000;
/// Passes over the block, and how long to listen afterwards, as in the
/// phone script.
const PASSES: u32 = 2;
const LISTEN: Duration = Duration::from_secs(3);
/// How many identities to try before giving up on a stable one.
const MAX_TRIES: u32 = 8;

#[derive(Clone, Copy, PartialEq)]
enum Role {
    A,
    B,
    Solo,
}

struct Args {
    role: Role,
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
    let role = match role.as_deref() {
        Some("a") => Role::A,
        Some("b") => Role::B,
        Some("solo") => Role::Solo,
        _ => bail!("--role must be a, b or solo"),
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
        role,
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

/// Asks both STUN servers where socket `sock` appears, and says so.
fn locate(
    warp: &mut Warp,
    sock: usize,
    label: &str,
) -> Result<(SocketAddrV4, Option<SocketAddrV4>)> {
    let local = warp.local_port(sock);
    let mine = stun::public_address_on(warp, sock, stun::SERVER)?;
    let second = stun::public_address_on(warp, sock, stun::SECOND).ok();
    say(format!(
        "{label}: inner port {local} appears as {mine} (block {}-{}) to Cloudflare, as {} to Google",
        block_of(mine.port()),
        block_of(mine.port()) + 511,
        second.map_or("nothing".into(), |a| format!(
            "{a} (block {}){}",
            block_of(a.port()),
            if *a.ip() == *mine.ip() && block_of(a.port()) == block_of(mine.port()) {
                ", same IP and block"
            } else {
                ", DIFFERENT IP or block"
            }
        ))
    ));
    Ok((mine, second))
}

/// Writes the sweep's numbers into the attempt's line and the log.
fn report(sweep: &Sweep, line: &mut serde_json::Value) {
    say(format!(
        "sweep: sent {} probes, received {} from {} distinct peer ports, {} self hits, {} from strangers",
        sweep.probes_sent,
        sweep.probes_received,
        sweep.ports_heard_from,
        sweep.self_hits,
        sweep.strangers
    ));
    for sample in &sweep.stranger_samples {
        say(format!("  stranger: {sample}"));
    }
    line["probes_sent"] = sweep.probes_sent.into();
    line["probes_received"] = sweep.probes_received.into();
    line["ports_heard_from"] = sweep.ports_heard_from.into();
    line["self_hits"] = sweep.self_hits.into();
    line["strangers"] = sweep.strangers.into();
    line["stranger_samples"] = sweep.stranger_samples.clone().into();
    line["connected"] = sweep.path.is_some().into();
    line["ms_to_connect"] = sweep.ms_to_connect.into();
}

/// Pings over a verified path and writes the result into the line.
fn keep(punch: &mut Punch, sweep: &Sweep, hold: Duration, line: &mut serde_json::Value) {
    let Some(path) = sweep.path else {
        say("no verified path");
        return;
    };
    say(format!(
        "CONNECTED in {} ms: peer {} <-> our public port {}",
        sweep.ms_to_connect.unwrap_or(0),
        path.peer,
        path.mine
    ));
    let (pings, pongs, mut rtts) = punch.hold(path, hold);
    rtts.sort_by(f64::total_cmp);
    let median = rtts.get(rtts.len() / 2).copied();
    say(format!(
        "held {} s: {pongs}/{pings} pings answered, rtt min {:?} median {:?} max {:?} ms",
        hold.as_secs(),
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
}

/// One attempt of the two-runner experiment. Returns whether it connected.
fn duel(
    warp: &mut Warp,
    channel: &mut Channel,
    me: u8,
    attempt: u32,
    hold: Duration,
    line: &mut serde_json::Value,
) -> Result<bool> {
    warp.rebind();
    let (mine, second) = locate(warp, 0, "us")?;
    line["mine"] = mine.to_string().into();
    line["mine_second"] = second.map(|a| a.to_string()).into();
    let peer = meet(channel, warp, attempt, mine)?;
    say(format!(
        "peer is at {peer} (block {}-{})",
        block_of(peer.port()),
        block_of(peer.port()) + 511
    ));
    line["peer_addr"] = peer.to_string().into();
    let (start_ms, token) = agree(channel, warp, me, attempt)?;
    say(format!(
        "sweeping in {} ms",
        start_ms.saturating_sub(now_ms())
    ));
    let mut punch = Punch {
        warp,
        agents: vec![Agent { sock: 0, me }],
        token,
        peer_ip: *peer.ip(),
        peer_block: block_of(peer.port()),
    };
    let sweep = punch.sweep(start_ms, PASSES, LISTEN);
    report(&sweep, line);
    keep(&mut punch, &sweep, hold, line);
    let _ = channel.say(Say::Done {
        attempt,
        connected: sweep.path.is_some(),
    });
    Ok(sweep.path.is_some())
}

/// One attempt of the one-runner control. Returns whether it connected.
fn solo(warp: &mut Warp, hold: Duration, line: &mut serde_json::Value) -> Result<bool> {
    warp.rebind();
    warp.open_socket();
    let (first, first_second) = locate(warp, 0, "socket A")?;
    let (other, other_second) = locate(warp, 1, "socket B")?;
    line["mine"] = first.to_string().into();
    line["mine_second"] = first_second.map(|a| a.to_string()).into();
    line["other"] = other.to_string().into();
    line["other_second"] = other_second.map(|a| a.to_string()).into();
    if first.ip() != other.ip() || block_of(first.port()) != block_of(other.port()) {
        say("the two sockets got different IPs or blocks; skipping the sweep");
        line["connected"] = false.into();
        return Ok(false);
    }
    let mut punch = Punch {
        warp,
        agents: vec![Agent { sock: 0, me: 0 }, Agent { sock: 1, me: 1 }],
        token: rand::random(),
        peer_ip: *first.ip(),
        peer_block: block_of(first.port()),
    };
    let sweep = punch.sweep(now_ms(), PASSES, LISTEN);
    report(&sweep, line);
    keep(&mut punch, &sweep, hold, line);
    Ok(sweep.path.is_some())
}

/// Registers identities until one is stable or the tries run out.
///
/// A stable identity shows one public IP and one 512-port block to every
/// destination. A scattered one spreads its flows over several exit IPs and
/// blocks, so no one can tell a peer where its packets will come from. Each
/// try registers, brings the tunnel up, and asks Cloudflare's STUN server and
/// Google's from one socket and Cloudflare's from a second. A brand-new
/// identity also sometimes never answers the handshake; that counts as a
/// failed try too.
fn stable_identity(name: &str, out: Option<&mut std::fs::File>) -> Result<Warp> {
    let mut verdicts = Vec::new();
    let mut found = None;
    for attempt in 1..=MAX_TRIES {
        say(format!(
            "{name}: registering identity {attempt}/{MAX_TRIES}"
        ));
        let identity = register::register()?;
        let mut warp = match Warp::connect(&identity) {
            Ok(warp) => warp,
            Err(e) => {
                say(format!("  {e}"));
                verdicts.push("no handshake".to_string());
                continue;
            }
        };
        warp.rebind();
        warp.open_socket();
        let first = stun::public_address_on(&mut warp, 0, stun::SERVER);
        let second = stun::public_address_on(&mut warp, 0, stun::SECOND);
        let other = stun::public_address_on(&mut warp, 1, stun::SERVER);
        let (Ok(first), Ok(second), Ok(other)) = (first, second, other) else {
            say("  a STUN request got no answer");
            verdicts.push("no STUN answer".to_string());
            continue;
        };
        let stable = first.ip() == second.ip()
            && first.ip() == other.ip()
            && block_of(first.port()) == block_of(second.port());
        let verdict = format!(
            "{}: socket 0 is {first} to Cloudflare and {second} to Google; socket 1 is {other} to Cloudflare",
            if stable { "stable" } else { "scattered" }
        );
        say(format!("  {verdict}"));
        verdicts.push(verdict);
        if stable {
            found = Some((attempt, warp));
            break;
        }
    }
    if let Some(f) = out {
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "setup": name,
                "tries": verdicts.len(),
                "stable": found.is_some(),
                "verdicts": verdicts,
            })
        )?;
    }
    let Some((tries, warp)) = found else {
        bail!("no stable identity in {MAX_TRIES} tries");
    };
    say(format!(
        "{name}: stable identity after {tries} tries; WireGuard is up"
    ));
    Ok(warp)
}

fn main() -> Result<()> {
    let args = args()?;
    let name = match args.role {
        Role::A => "A",
        Role::B => "B",
        Role::Solo => "solo",
    };
    let mut out = match &args.out {
        Some(path) => Some(std::fs::File::create(path)?),
        None => None,
    };
    let mut warp = stable_identity(name, out.as_mut())?;
    let mut channel = match args.role {
        Role::Solo => None,
        Role::A => Some(Channel::open(&args.seed, 0)?),
        Role::B => Some(Channel::open(&args.seed, 1)?),
    };
    if channel.is_some() {
        say("MQTT channel open");
    }

    let mut connected = 0;
    for attempt in 1..=args.attempts {
        say(format!("=== attempt {attempt}/{} ===", args.attempts));
        let mut line = serde_json::json!({ "attempt": attempt, "peer": name });
        let ok = match channel.as_mut() {
            Some(channel) => {
                let me = if args.role == Role::A { 0 } else { 1 };
                duel(&mut warp, channel, me, attempt, args.hold, &mut line)?
            }
            None => solo(&mut warp, args.hold, &mut line)?,
        };
        connected += u32::from(ok);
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
        "SUMMARY {name}: connected in {connected} of {} attempts (tunnel errors: {})",
        args.attempts, warp.dropped
    ));
    Ok(())
}
