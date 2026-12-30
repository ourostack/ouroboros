//! `ouro-v2 flight`: where one flight stands and, with `--watch`, a line each time the traveller's
//! plans change, until it is over.
//!
//! FlightByte has the times, gates and which plane it is, for any airline. adsb.lol says where that
//! plane is, so we can see it can't be there in time before the airline says so. The FAA lists
//! ground stops and delays at US airports. adsb.lol is free, so near departure and arrival it is
//! asked every minute and the watch says at once that the plane took off or landed. The watch is an ordinary program run by `shell` with
//! `wake_on: line`, which does the waking, listing, cancelling and restarting.

use crate::ax::{AxRef, OutcomeBuilder};
use crate::backup_cli::reply;
use crate::memory_cli::shell_word;
use crate::{ExecResult, Parsed, Stdout, TOOL_NAME, arg, failure, flag, next_step};
use ouro_arc::{format_iso8601_utc, parse_iso8601_utc_ms};
use ouro_core::{OsRng, random_hex};
use ouro_daemon::Daemon;
use ouro_daemon::credentials::{CredentialError, CredentialLookup};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MIN: u64 = 60_000;
const HOUR: u64 = 60 * MIN;
/// A smaller move than this isn't news. 15 min: the US DOT counts a flight late from there on
/// (lane flights-tell-us-themselves, 2026-12-23).
const MOVED: u64 = 15 * MIN;
/// Gates are news this close to departure; earlier they still move. 3 h: when FlightByte starts
/// refreshing every minute (lane flights-tell-us-themselves, 2026-12-23; a guess).
const GATE_NEWS: u64 = 3 * HOUR;
/// Straight-line speed of the incoming plane, in knots, and its landing plus turnaround. Both lean
/// fast, so a plane we call late really is (lane flights-tell-us-themselves, 2026-12-23; a guess).
const KNOTS: f64 = 500.0;
const TURNAROUND: u64 = 35 * MIN;
/// Fewer lookups left than this and the watch slows down: one flight's worth (Slugger asked for a
/// warning before they run out, 2026-12-23).
const LOW: u64 = 30;
/// The longest a flight's watch lasts, in minutes: 30 days, the most `shell` took until 2026-12-25.
const LONGEST: u64 = 43_200;
/// How long after landing to wait for the bag belt (lane flights-tell-us-themselves, 2026-12-23;
/// a guess).
const BELT_WAIT: u64 = 45 * MIN;
/// A flight not over this long after it was due has been lost by the data, and the watch ends (lane
/// flights-tell-us-themselves, 2026-12-23; a guess, above the longest diversion).
const LOST_AFTER: u64 = 12 * HOUR;
/// When the plane is looked at every minute: from this long before it leaves, then from this long
/// before it arrives, each until `PLANE_UNTIL` after. Planes leave a little early and land up to
/// half an hour early. The end keeps a flight the data lost from using up the 500 looks a day
/// adsb.lol gives each internet address (lane flights-tell-us-themselves, 2026-12-24; guesses, as
/// are the four below).
const BEFORE_LEAVING: u64 = 10 * MIN;
const BEFORE_ARRIVING: u64 = 45 * MIN;
const PLANE_UNTIL: u64 = 2 * HOUR;
/// Until the plane has just been seen taxiing here it's looked at this often instead: from the gate,
/// or from another flight, to the air takes longer. A long delay then stays far from the 500 a day.
const NOT_TAXIING: u64 = 4 * MIN;
/// In the air counts as taking off only this soon after being seen on the ground, and this close by
/// in nautical miles; otherwise it may be back from another trip.
const JUST: u64 = 10 * MIN;
const NEARBY: f64 = 40.0;
/// How long to leave adsb.lol alone when it refuses without saying how long.
const REFUSED: u64 = 15 * MIN;

/// Where each answer comes from; tests put a local server here.
struct Sources {
    flights: String,
    planes: String,
    airports: String,
    faa: String,
    key: String,
}

/// The flight asked for: `AS`, `342`, its local departure date, and the leg.
struct Ask {
    carrier: String,
    number: String,
    date: String,
    from: Option<String>,
    to: Option<String>,
}

/// A time as the airport's clocks show it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct When {
    ms: u64,
    says: String,
}

#[derive(Clone, Debug, Default)]
struct End {
    airport: String,
    icao: String,
    gate: Option<String>,
    belt: Option<String>,
    scheduled: Option<When>,
    best: Option<When>,
    actual: Option<When>,
}

#[derive(Clone, Debug, Default)]
struct Flight {
    name: String,
    phase: String,
    from: End,
    to: End,
    tail: Option<String>,
    /// What its pilots call it on the radio if they use the flight's number: `BAW` and `1446`.
    callsign: (String, String),
    diverted: Option<String>,
    legs: Vec<String>,
}

/// What the watch has said, so it says only what is new, also after a restart.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Told {
    leaves: Option<When>,
    arrives: Option<When>,
    gate: Option<String>,
    left: bool,
    /// When that was seen or said.
    left_at: u64,
    landed_ms: Option<u64>,
    diverted: Option<String>,
    /// The plane last said to be late and by how much; said again when that grows by an hour.
    plane_late: Option<(String, u64)>,
    faa: Vec<String>,
    unpublished: bool,
    blind: bool,
    low: bool,
    /// The airports, which don't move.
    origin: Option<(f64, f64)>,
    destination: Option<(f64, f64)>,
    /// The plane (`reg/N123`) seen on the ground where the flight leaves from, and when.
    on_ground: Option<(String, u64)>,
    /// When it was last seen taxiing there.
    taxied: u64,
    /// The plane seen in the air on this flight.
    up: Option<String>,
    /// adsb.lol asked to be left alone until then.
    planes_after: u64,
}

/// Where a plane is, as adsb.lol hears it.
struct Plane {
    at: (f64, f64),
    /// `None` when it doesn't say.
    on_ground: Option<bool>,
    parked: bool,
    callsign: String,
}

impl Plane {
    fn read(found: &Value) -> Option<Self> {
        let plane = &found["ac"][0];
        let ground = plane["alt_baro"] == "ground";
        let knots = plane["gs"].as_f64();
        // A parked jet was heard "in the air" at 0 knots (Oakland, 2026-12-24); airliners fly at
        // over 100.
        let flying = plane["alt_baro"].is_number() && knots.is_some_and(|knots| knots > 80.0);
        Some(Self {
            at: (plane["lat"].as_f64()?, plane["lon"].as_f64()?),
            on_ground: (ground || flying).then_some(ground),
            parked: ground && knots.is_some_and(|knots| knots < 1.0),
            callsign: plane["flight"].as_str().unwrap_or_default().trim().into(),
        })
    }

    /// Whether it says it flies `number`, or `None` when it can't be told. The airline in front may
    /// be one flying it for the airline on the ticket. Letters in the number say nothing: BA flies
    /// `BAW858V`.
    fn flies(&self, number: &str) -> Option<bool> {
        let said = self.callsign.get(3..).unwrap_or_default();
        (said == number || said.parse::<u32>().is_ok()).then(|| said == number)
    }
}

/// Why a look failed.
#[derive(Debug)]
struct Miss {
    status: u16,
    says: String,
    retry_ms: Option<u64>,
}

impl Miss {
    /// Nothing under that number, rather than no leg between the airports named.
    fn unpublished(&self) -> bool {
        self.status == 404 && !self.says.contains("no leg")
    }
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    u64::try_from(now.unwrap_or_default().as_millis()).unwrap_or(u64::MAX)
}

fn get(url: &str, key: Option<&str>) -> Result<Value, Miss> {
    Ok(get_counted(url, key)?.0)
}

/// The answer, and how many lookups are left this month where the source says.
fn get_counted(url: &str, key: Option<&str>) -> Result<(Value, Option<u64>), Miss> {
    // 30 s: a lookup that goes upstream takes seconds (lane flights-tell-us-themselves,
    // 2026-12-23; a guess).
    let mut request = ureq::get(url).timeout(Duration::from_secs(30));
    if let Some(key) = key {
        request = request.set("x-api-key", key);
    }
    let miss = |status, says: String, retry_ms| Miss {
        status,
        says,
        retry_ms,
    };
    match request.call() {
        Ok(answer) => {
            let left = answer.header("x-ratelimit-remaining-month");
            let left = left.and_then(|s| s.parse().ok());
            answer
                .into_string()
                .map_err(|e| e.to_string())
                .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
                .map(|v| (v, left))
                .map_err(|e| miss(0, format!("an unreadable answer ({e})"), None))
        }
        Err(ureq::Error::Status(status, answer)) => {
            let seconds: Option<u64> = answer.header("retry-after").and_then(|s| s.parse().ok());
            let body = answer.into_string().unwrap_or_default();
            let body: Value = serde_json::from_str(&body).unwrap_or_default();
            let says = body["message"].as_str().map_or_else(
                || format!("HTTP {status}"),
                |s| s.trim_end_matches('.').into(),
            );
            Err(miss(status, says, seconds.map(|s| s.saturating_mul(1000))))
        }
        Err(ureq::Error::Transport(e)) => {
            Err(miss(0, format!("no connection ({})", e.kind()), None))
        }
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

impl Ask {
    fn parse(
        flight: &str,
        date: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Self, String> {
        let flight: String = flight.to_uppercase().split_whitespace().collect();
        let letters = flight
            .bytes()
            .take(3)
            .filter(u8::is_ascii_alphabetic)
            .count();
        let split = if letters == 3 { 3 } else { 2 };
        let (carrier, number) = flight.split_at_checked(split).unwrap_or(("", ""));
        let sound = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
        let lettered = carrier.contains(|c: char| c.is_ascii_alphabetic());
        if !lettered
            || !sound(carrier)
            || !sound(number)
            || !number.starts_with(|c: char| c.is_ascii_digit())
        {
            return Err(format!("`{flight}` isn't a flight number like XY123"));
        }
        if date.len() != 10 || parse_iso8601_utc_ms(&format!("{date}T00:00:00Z")).is_err() {
            return Err(format!("`{date}` isn't a date like 2026-12-24"));
        }
        let airport = |code: Option<&str>| match code.map(str::to_uppercase) {
            Some(code) if !sound(&code) => Err(format!("`{code}` isn't an airport code like SEA")),
            code => Ok(code),
        };
        Ok(Self {
            carrier: carrier.into(),
            number: number.into(),
            date: date.into(),
            from: airport(from)?,
            to: airport(to)?,
        })
    }

    /// The legs to choose from, when the airports named don't settle which one `f` should be.
    fn unsure(&self, f: &Flight) -> Option<String> {
        let start = format!("{}-", f.from.airport);
        let same_start = f.legs.iter().filter(|leg| leg.starts_with(&start)).count() > 1;
        let sure = self.from.is_some() && (self.to.is_some() || !same_start);
        (f.legs.len() > 1 && !sure)
            .then(|| format!("{} has several legs: {}", self.name(), f.legs.join(", ")))
    }

    fn name(&self) -> String {
        format!("{}{} on {}", self.carrier, self.number, self.date)
    }

    /// Midnight UTC on the flight's date.
    fn day_ms(&self) -> u64 {
        parse_iso8601_utc_ms(&format!("{}T00:00:00Z", self.date)).unwrap_or_default()
    }
}

impl When {
    /// `14:20 EST`, with the day when it isn't the flight's.
    fn read(v: &Value, date: &str) -> Option<Self> {
        let local = v["local"].as_str()?;
        let (day, time) = (local.get(..10)?, local.get(11..16)?);
        let zone = v["timezone"].as_str().unwrap_or("local time");
        let mut says = format!("{time} {zone}");
        if day != date {
            let _ = write!(says, " on {day}");
        }
        let ms = parse_iso8601_utc_ms(v["utc"].as_str()?).ok()?;
        Some(Self { ms, says })
    }
}

impl End {
    fn read(v: &Value, date: &str) -> Self {
        let time = |name: &str| When::read(&v["times"][name], date);
        let (scheduled, actual) = (time("scheduledGate"), time("actualGate"));
        let gate = text(&v["gate"]).map(|gate| match text(&v["terminal"]) {
            Some(terminal) if !gate.starts_with(&terminal) => {
                format!("{gate} (terminal {terminal})")
            }
            _ => gate,
        });
        let airport = &v["airport"];
        Self {
            airport: text(&airport["iata"])
                .or_else(|| text(&airport["code"]))
                .unwrap_or_default(),
            icao: text(&airport["icao"]).unwrap_or_default(),
            gate,
            belt: text(&v["baggage"]),
            best: actual
                .clone()
                .or_else(|| time("estimatedGate"))
                .or_else(|| scheduled.clone()),
            scheduled,
            actual,
        }
    }

    /// `14:20 EST from gate C4 (was 13:30 EST)`.
    fn says(&self) -> String {
        let Some(best) = &self.best else {
            return "at an unknown time".into();
        };
        let was = self.scheduled.as_ref().filter(|s| s.says != best.says);
        let was = was.map_or(String::new(), |s| format!(" (scheduled {})", s.says));
        let gate = self
            .gate
            .as_ref()
            .map_or(String::new(), |g| format!(", gate {g}"));
        format!("{}{was}{gate}", best.says)
    }
}

impl Flight {
    fn read(v: &Value, date: &str) -> Self {
        let legs = v["alternates"].as_array().into_iter().flatten().map(|leg| {
            let at = |k: &str| leg[k].as_str().unwrap_or("?");
            format!(
                "{}-{} at {}",
                at("departureIata"),
                at("arrivalIata"),
                at("scheduledDepartureLocal")
            )
        });
        Self {
            name: format!(
                "{}{}",
                v["carrierCode"].as_str().unwrap_or_default(),
                v["flightNumber"].as_str().unwrap_or_default()
            ),
            phase: text(&v["status"]["phase"]).unwrap_or_default(),
            from: End::read(&v["departure"], date),
            to: End::read(&v["arrival"], date),
            tail: text(&v["equipment"]["tailNumber"]),
            callsign: (
                text(&v["carrier"]["icao"]).unwrap_or_default(),
                text(&v["flightNumber"]).unwrap_or_default(),
            ),
            diverted: text(&v["diverted"]["airport"]["iata"])
                .or_else(|| text(&v["diverted"]["airport"]["code"])),
            legs: legs.collect(),
        }
    }

    fn left(&self) -> bool {
        self.from.actual.is_some()
            || matches!(
                self.phase.as_str(),
                "departed" | "en_route" | "landed" | "arrived"
            )
    }

    fn landed(&self) -> bool {
        self.to.actual.is_some() || matches!(self.phase.as_str(), "landed" | "arrived")
    }

    fn cancelled(&self) -> bool {
        self.phase == "cancelled"
    }

    /// When it should be over: its arrival, or its departure where the arrival isn't known.
    fn due(&self) -> Option<u64> {
        let best = self.to.best.as_ref().or(self.from.best.as_ref());
        best.map(|w| w.ms)
    }

    /// Where it stands, in one line.
    fn says(&self) -> String {
        let route = format!("{} {} to {}", self.name, self.from.airport, self.to.airport);
        if self.cancelled() {
            return format!("{route} is cancelled.");
        }
        let gone = match (self.landed(), self.left()) {
            (true, _) => ", has landed",
            (_, true) => ", in the air",
            _ => "",
        };
        let diverted = self.diverted.as_ref();
        let diverted = diverted.map_or(String::new(), |to| format!(", diverted to {to}"));
        let belt = self.to.belt.as_ref();
        let belt = belt.map_or(String::new(), |b| format!(", bags at {b}"));
        format!(
            "{route}{gone}{diverted}: leaves {}; arrives {}{belt}.",
            self.from.says(),
            self.to.says()
        )
    }

    /// How long to wait before looking again: about 25 looks for a flight followed from the day
    /// before, of the 120 a month FlightByte gives free (Slugger asked for 30 at most, 2026-12-23).
    fn pause(&self, now: u64, few: bool) -> u64 {
        if self.landed() {
            return 15 * MIN;
        }
        if self.diverted.is_some() {
            return HOUR;
        }
        // Until it leaves, then until it lands; each look aims at the start of the next, closer
        // stretch. A flight can land well before the time it first gave.
        let next = if self.left() { &self.to } else { &self.from };
        let left = next.best.as_ref().map_or(0, |w| w.ms.saturating_sub(now));
        let (every, until) = match left {
            d if d > 24 * HOUR => (12 * HOUR, 24 * HOUR),
            d if d > 6 * HOUR => (6 * HOUR, 6 * HOUR),
            d if d > 2 * HOUR => (HOUR, 2 * HOUR),
            d if d > HOUR && self.left() => (30 * MIN, HOUR),
            _ => (15 * MIN, 0),
        };
        let every = if few { every * 2 } else { every };
        every.min(left - until.min(left)).max(15 * MIN)
    }
}

impl Sources {
    fn flight(&self, ask: &Ask) -> Result<(Flight, Option<u64>), Miss> {
        let mut url = format!(
            "{}/v1/flights/{}/{}/{}?",
            self.flights, ask.carrier, ask.number, ask.date
        );
        for (name, code) in [("origin", &ask.from), ("destination", &ask.to)] {
            if let Some(code) = code {
                let _ = write!(url, "{name}={code}&");
            }
        }
        let (found, left) = get_counted(&url, Some(&self.key))?;
        Ok((Flight::read(&found, &ask.date), left))
    }

    fn airport(&self, icao: &str) -> Option<(f64, f64)> {
        let url = format!("{}/api/data/airport?ids={icao}&format=json", self.airports);
        let found = get(&url, None).ok()?;
        Some((found[0]["lat"].as_f64()?, found[0]["lon"].as_f64()?))
    }

    /// The plane under `reg/N123` or `callsign/ABC12`, if anyone hears it and adsb.lol hasn't
    /// asked to be left alone.
    fn plane(&self, under: &str, told: &mut Told, now: u64) -> Option<Plane> {
        if now < told.planes_after {
            return None;
        }
        match get(&format!("{}/v2/{under}", self.planes), None) {
            Ok(found) => Plane::read(&found),
            Err(miss) => {
                let refused = (miss.status == 429).then_some(REFUSED);
                told.planes_after = now + miss.retry_ms.or(refused).unwrap_or(0);
                None
            }
        }
    }

    /// The FAA's stops and delays at this flight's airports, each with whether it covers the time
    /// it leaves, or `None` when it can't be read. Stops and ground delays hold flights on their way
    /// *to* an airport.
    fn faa(&self, f: &Flight, now: u64) -> Option<Vec<(String, bool)>> {
        let leaves = f.from.best.as_ref()?.ms;
        let soon = leaves.saturating_sub(now) < GATE_NEWS;
        let airports = get(&format!("{}/api/airport-events", self.faa), None).ok()?;
        let mut held = Vec::new();
        for airport in airports.as_array()? {
            let id = airport["airportId"].as_str().unwrap_or_default();
            for (kind, at, what) in [
                ("groundStop", &f.to.airport, "stopped flights to"),
                ("groundDelay", &f.to.airport, "is holding back flights to"),
                (
                    "departureDelay",
                    &f.from.airport,
                    "reports departure delays at",
                ),
            ] {
                let event = &airport[kind];
                if id != at || event.is_null() {
                    continue;
                }
                let end = event["endTime"].as_str();
                let covers = match end.and_then(|end| parse_iso8601_utc_ms(end).ok()) {
                    Some(end) => leaves < end,
                    None => soon,
                };
                held.push((format!("The FAA {what} {at}"), covers));
            }
        }
        Some(held)
    }
}

/// Great-circle distance in nautical miles.
fn miles((a_lat, a_lon): (f64, f64), (b_lat, b_lon): (f64, f64)) -> f64 {
    let (a, b) = (a_lat.to_radians(), b_lat.to_radians());
    let half = |d: f64| (d / 2.0).sin().powi(2);
    let h = half(b - a) + a.cos() * b.cos() * half((b_lon - a_lon).to_radians());
    2.0 * 3440.065 * h.sqrt().asin()
}

/// The warning when the plane, `away` miles off, can't be there in time: which one, how late, and
/// the words. Within 5 miles it's here. FlightByte can name the old plane for minutes after a swap.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn plane_warning(f: &Flight, away: Option<f64>, now: u64) -> Option<(String, u64, String)> {
    let (leaves, tail) = (f.from.best.as_ref()?, f.tail.clone()?);
    let away = away.filter(|away| *away >= 5.0)?;
    let ready = now + (away / KNOTS * 3_600_000.0) as u64 + TURNAROUND;
    let late = ready.checked_sub(leaves.ms).filter(|late| *late >= MOVED)?;
    let says = format!(
        "FlightByte says its plane is {tail}, still {away:.0} nautical miles from {}, so it will probably \
         leave at least {} min late. If the airline shows another plane, ignore this. The airline \
         still says {}: be there for that.",
        f.from.airport,
        late / MIN,
        leaves.says
    );
    Some((tail, late, says))
}

/// Whether `new` is far enough from what was said to say again.
fn moved(told: Option<&When>, new: Option<&When>) -> bool {
    matches!((told, new), (Some(a), Some(b)) if a.ms.abs_diff(b.ms) >= MOVED)
}

/// What changed for the traveller since `told`, which then holds it.
fn news(
    told: &mut Told,
    f: &Flight,
    away: Option<f64>,
    faa: Option<Vec<(String, bool)>>,
    now: u64,
) -> Vec<String> {
    let mut lines = Vec::new();
    if f.cancelled() {
        return vec![format!(
            "{} {} to {} is cancelled. This watch stops here.",
            f.name, f.from.airport, f.to.airport
        )];
    }
    if f.diverted.is_some() && f.diverted != told.diverted {
        let to = f.diverted.clone().unwrap_or_default();
        lines.push(format!(
            "Diverted to {to} instead of {}. Watching where it goes next.",
            f.to.airport
        ));
        told.diverted.clone_from(&f.diverted);
    }
    // Its plane may be seen landing before the airline says so.
    if f.landed() || told.landed_ms.is_some() {
        if told.landed_ms.is_none() {
            told.landed_ms = Some(now);
            lines.push(format!("Landed: at {} {}.", f.to.airport, f.to.says()));
        }
        if let Some(belt) = &f.to.belt {
            lines.push(format!("Bags at {belt}."));
        }
        return lines;
    }
    let arrives = f.to.best.as_ref().map_or("at an unknown time", |w| &w.says);
    let leaving = f
        .from
        .best
        .as_ref()
        .map_or("at an unknown time", |w| &w.says);
    let was = |w: &Option<When>, now: &str| {
        let w = w.as_ref().filter(|w| w.says != now);
        w.map_or(String::new(), |w| format!(" (was {})", w.says))
    };
    // It came back, or that was another trip after all: it now leaves well after it was seen to.
    let best = f.from.best.as_ref();
    let later = best.is_some_and(|w| w.ms > told.left_at + MOVED);
    if !f.left() && later {
        (told.up, told.left) = (None, false);
    }
    if f.left() {
        if !told.left {
            lines.push(format!(
                "Left {} at {leaving}, arrives {arrives}.",
                f.from.airport
            ));
            (told.left, told.left_at, told.arrives) = (true, now, f.to.best.clone());
        }
    } else if told.up.is_none() && moved(told.leaves.as_ref(), f.from.best.as_ref()) {
        lines.push(format!(
            "Now leaves {leaving}{}, arrives {arrives}{}.",
            was(&told.leaves, leaving),
            was(&told.arrives, arrives)
        ));
        (told.leaves, told.arrives) = (f.from.best.clone(), f.to.best.clone());
    }
    if moved(told.arrives.as_ref(), f.to.best.as_ref()) {
        lines.push(format!(
            "Now arrives {arrives}{}.",
            was(&told.arrives, arrives)
        ));
        told.arrives = f.to.best.clone();
    }
    // A time first known after the watch began.
    told.leaves = told.leaves.take().or_else(|| f.from.best.clone());
    told.arrives = told.arrives.take().or_else(|| f.to.best.clone());
    if f.left() || told.up.is_some() {
        return lines;
    }
    let near = f
        .from
        .best
        .as_ref()
        .is_some_and(|w| w.ms.saturating_sub(now) < GATE_NEWS);
    if near && f.from.gate.is_some() && f.from.gate != told.gate {
        let was = told
            .gate
            .as_ref()
            .map_or(String::new(), |g| format!(" (was {g})"));
        lines.push(format!(
            "Gate {}{was}.",
            f.from.gate.clone().unwrap_or_default()
        ));
        told.gate = f.from.gate.clone();
    }
    match (plane_warning(f, away, now), told.plane_late.take()) {
        (Some((tail, late, says)), was) => {
            // The same plane, not an hour later than was said.
            let was = was.filter(|(t, said)| *t == tail && late < said + HOUR);
            if was.is_none() {
                lines.push(says);
            }
            told.plane_late = was.or(Some((tail, late)));
        }
        (None, Some((old, late))) => match f.tail.as_ref().filter(|new| **new != old) {
            Some(new) => lines.push(format!(
                "Over: the warning about plane {old}; it's {new} now. Leaves {leaving}."
            )),
            None if away.is_some() => lines.push(format!(
                "Over: the warning about plane {old}. Leaves {leaving}."
            )),
            // Out of sight, so nothing new.
            None => told.plane_late = Some((old, late)),
        },
        (None, None) => {}
    }
    if let Some(held) = faa {
        told.faa.retain(|event| {
            let on = held.iter().any(|(e, _)| e == event);
            if !on {
                lines.push(format!("Over: \"{event}\". Leaves {leaving}."));
            }
            on
        });
        for (event, covers) in held {
            if covers && !told.faa.contains(&event) {
                lines.push(format!(
                    "{event}, so it may leave late. The airline says {leaving}."
                ));
                told.faa.push(event);
            }
        }
    }
    lines
}

/// Where the flight's plane is, in miles from its departure airport.
fn plane_away(src: &Sources, told: &mut Told, f: &Flight, now: u64) -> Option<f64> {
    let tail = f.tail.as_deref().filter(|_| !f.left() && !f.cancelled())?;
    if told.origin.is_none() {
        told.origin = src.airport(&f.from.icao);
    }
    let plane = src.plane(&format!("reg/{tail}"), told, now)?;
    Some(miles(told.origin?, plane.at))
}

/// When to start looking at the plane every minute, if there is anything left to see it do.
fn plane_from(told: &Told, f: &Flight, now: u64) -> Option<u64> {
    if f.cancelled() || f.diverted.is_some() || f.landed() || told.landed_ms.is_some() {
        return None;
    }
    let (end, before) = if airborne(told, f, now) {
        (&f.to, BEFORE_ARRIVING)
    } else {
        (&f.from, BEFORE_LEAVING)
    };
    let due = end.best.as_ref()?.ms;
    let from = due.saturating_sub(before).max(told.planes_after);
    (now < due + PLANE_UNTIL).then_some(from)
}

/// Seen to take off, or gone for an hour, when a takeoff nobody heard is long past.
fn airborne(told: &Told, f: &Flight, now: u64) -> bool {
    let gone = f.from.best.as_ref().is_some_and(|w| now >= w.ms + HOUR);
    told.up.is_some() || f.left() && gone
}

/// Says that the flight took off or landed, the minute its plane does. Its times and gates come
/// from the airline, up to 15 minutes later.
fn plane_news(
    told: &mut Told,
    f: &Flight,
    plane: &Plane,
    src: &Sources,
    now: u64,
) -> Option<String> {
    let this = plane.flies(&f.callsign.1);
    // Another flight's number, or none at all.
    if this == Some(false) {
        told.on_ground = None;
    }
    if this == Some(false) || plane.callsign.is_empty() {
        return None;
    }
    let on_ground = plane.on_ground?;
    let under = plane_under(f);
    let up = airborne(told, f, now);
    let (end, spot) = if up {
        (&f.to, &mut told.destination)
    } else {
        (&f.from, &mut told.origin)
    };
    *spot = spot.or_else(|| src.airport(&end.icao));
    let away = miles((*spot)?, plane.at);
    let which = f.tail.as_ref().map_or(String::new(), |t| format!(" ({t})"));
    if up {
        if !on_ground && this == Some(true) {
            told.up = under;
        } else if on_ground && told.up == under && away <= 5.0 {
            // Heard flying it, so it isn't another plane parked there.
            told.landed_ms = Some(now);
            return Some(format!("Its plane{which} just landed at {}.", end.airport));
        }
        return None;
    }
    if on_ground {
        if away <= 5.0 && !plane.parked {
            told.taxied = now;
        }
        told.on_ground = under.filter(|_| away <= 5.0).map(|under| (under, now));
        return None;
    }
    // On the ground here just before: a plane in the air may be the one still coming in.
    let (was, when) = told.on_ground.take()?;
    if Some(&was) != under.as_ref() || now > when + JUST || away > NEARBY {
        return None;
    }
    (told.up, told.left, told.left_at) = (under, true, now);
    told.arrives = f.to.best.clone().or(told.arrives.take());
    let arrives = told.arrives.as_ref();
    let arrives = arrives.map_or(String::new(), |w| format!(", arrives {}", w.says));
    Some(format!(
        "Its plane{which} just took off from {}{arrives}.",
        end.airport
    ))
}

/// What to ask adsb.lol for: the plane, or else what its pilots call the flight.
fn plane_under(f: &Flight) -> Option<String> {
    let (airline, number) = &f.callsign;
    let named = (!airline.is_empty()).then(|| format!("callsign/{airline}{number}"));
    f.tail.as_ref().map(|t| format!("reg/{t}")).or(named)
}

/// Writes down what was said, so a restarted watch goes on from there.
fn keep(memory: &Path, told: &Told) -> Result<(), String> {
    let bytes = serde_json::to_vec(told).unwrap_or_default();
    let folder = memory.parent().unwrap_or(memory);
    std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(memory, bytes))
        .map_err(|e| format!("can't write {}: {e}", memory.display()))
}

/// Says `lines` on `out`, and answers whether anybody still reads it.
fn say(out: &mut dyn Write, ask: &Ask, lines: &[String]) -> Result<bool, String> {
    let said = lines
        .iter()
        .try_for_each(|line| writeln!(out, "{}: {line}", ask.name()))
        .and_then(|()| out.flush());
    match said {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// Looks until the flight is over or nobody reads `out`, saying each change on `out`. `wait` sleeps that many
/// milliseconds and `clock` tells the time. Answers whether the flight is over. `Err` says why it
/// gave up.
fn watch(
    src: &Sources,
    ask: &Ask,
    memory: &Path,
    out: &mut dyn Write,
    wait: &mut dyn FnMut(u64),
    clock: &dyn Fn() -> u64,
) -> Result<bool, String> {
    let kept = std::fs::read(memory).ok();
    let mut told: Option<Told> = kept.and_then(|kept| serde_json::from_slice(&kept).ok());
    let mut misses = 0;
    let mut seen: Option<Flight> = None;
    let mut due = ask.day_ms() + 24 * HOUR;
    loop {
        let now = clock();
        let (mut lines, mut over, mut pause) = (Vec::new(), false, 10 * MIN);
        match src.flight(ask) {
            Ok((f, left)) => {
                if let Some(legs) = ask.unsure(&f) {
                    return Err(legs);
                }
                misses = 0;
                let mut t = told.take().unwrap_or_else(|| Told {
                    leaves: f.from.best.clone(),
                    arrives: f.to.best.clone(),
                    gate: f.from.gate.clone(),
                    left: f.left(),
                    ..Told::default()
                });
                if std::mem::take(&mut t.unpublished) {
                    lines.push(format!("The airline has published it. {}", f.says()));
                    (t.leaves, t.arrives) = (f.from.best.clone(), f.to.best.clone());
                    t.gate.clone_from(&f.from.gate);
                }
                if std::mem::take(&mut t.blind) {
                    lines.push(format!("Seeing it again. {}", f.says()));
                }
                let away = plane_away(src, &mut t, &f, now);
                let faa = if f.left() { None } else { src.faa(&f, now) };
                lines.extend(news(&mut t, &f, away, faa, now));
                due = f.due().unwrap_or(due);
                let waited = t.landed_ms.is_some_and(|at| now >= at + BELT_WAIT);
                over = f.cancelled() || t.landed_ms.is_some() && (f.to.belt.is_some() || waited);
                let few = left.filter(|left| *left < LOW);
                pause = f.pause(now, few.is_some());
                if let Some(left) = few.filter(|_| !std::mem::replace(&mut t.low, true)) {
                    lines.push(format!(
                        "Only {left} FlightByte lookups are left this month, so looking half as often."
                    ));
                }
                (told, seen) = (Some(t), Some(f));
            }
            // Airlines' flights appear about two days ahead.
            Err(miss) if miss.unpublished() && now < ask.day_ms() => {
                told.get_or_insert_default().unpublished = true;
                pause = (12 * HOUR).min(ask.day_ms() - now).max(HOUR);
            }
            Err(miss) if matches!(miss.status, 400 | 401 | 404) => return Err(miss.says),
            Err(miss) => {
                misses += 1;
                let t = told.get_or_insert_default();
                pause = miss.retry_ms.unwrap_or(pause).max(MIN);
                if pause > HOUR && now + pause > due {
                    return Err(format!(
                        "{}, and the flight is over before the next look",
                        miss.says
                    ));
                }
                if !t.blind && (misses >= 3 || pause > HOUR) {
                    t.blind = true;
                    lines.push(format!(
                        "Can't see it: {}. Looking again at {}; ask the airline until then.",
                        miss.says,
                        format_iso8601_utc(now + pause)
                    ));
                }
            }
        }
        if !over && now > due + LOST_AFTER {
            lines.push("Lost track of it: it never showed as landed. Ask the airline.".into());
            over = true;
        }
        if !say(out, ask, &lines)? {
            return Ok(false);
        }
        // Said before it is kept: after a crash between the two it is said twice rather than never.
        if over {
            return Ok(true);
        }
        if let Some(told) = &told {
            keep(memory, told)?;
        }
        let until = now + pause;
        loop {
            let now = clock();
            let rest = until.saturating_sub(now);
            if rest == 0 {
                break;
            }
            let plane = told.as_mut().zip(seen.as_ref());
            let next =
                plane.and_then(|(t, f)| Some((plane_from(t, f, now)?, plane_under(f)?, t, f)));
            let Some((from, under, t, f)) = next else {
                wait(rest);
                break;
            };
            if from > now {
                wait(rest.min(from - now));
                continue;
            }
            let before = t.clone();
            let plane = src.plane(&under, t, now);
            if let Some(line) = plane.and_then(|p| plane_news(t, f, &p, src, now))
                && !say(out, ask, &[line])?
            {
                return Ok(false);
            }
            if *t != before {
                keep(memory, t)?;
            }
            let slow = !airborne(t, f, now) && now >= t.taxied + JUST;
            wait(rest.min(if slow { NOT_TAXIING } else { MIN }));
        }
    }
}

/// The `shell` call that watches the flight, for the agent to make as it is.
fn watch_call(command: String, look: &str, name: &str, minutes: u64) -> Value {
    json!({
        "command": command,
        "background": true,
        "wake_on": "line",
        "match": ".",
        "max_wakes": 100,
        "expires_in_minutes": minutes,
        "prompt": format!("Your watch on {name} has news. Its lines are current, so there's no need to look again: lookups are few. Tell whoever asked what it changes for them. If its job exited with code 0 and there is no news, say nothing: the flight is over. If it ended any other way, it stopped early: tell them nobody is watching now, and run `{look}` to start again."),
    })
}

fn refuse(code: &str, problem: String, fix: String) -> ExecResult {
    reply(failure("flight", code, problem, fix), String::new())
}

pub(crate) fn run(p: &Parsed, daemon: &Daemon, stdout: Stdout) -> ExecResult {
    let words = (
        arg(p, "flight").unwrap_or_default(),
        arg(p, "date").unwrap_or_default(),
    );
    let ask = match Ask::parse(words.0, words.1, flag(p, "from"), flag(p, "to")) {
        Ok(ask) => ask,
        Err(problem) => {
            let fix = format!("run `{TOOL_NAME} flight XY123 2027-03-04 --from JFK`");
            return refuse("not_a_flight", problem, fix);
        }
    };
    let key = daemon
        .credentials()
        .resolve("flightbyte", &CredentialLookup::default());
    let key = match key {
        Ok(key) => key,
        Err(e) => {
            let mut fix = format!(
                "pipe the key from your vault into `{TOOL_NAME} auth --provider flightbyte --credential-stdin`"
            );
            if matches!(e, CredentialError::Missing { .. }) {
                fix.push_str("; a free one, no card, is at https://app.flightbyte.dev/signup");
            }
            fix.push_str(". In a turn that isn't Family the shell can't read keys or the network, so the owner has to ask");
            return refuse("no_flightbyte_key", e.to_string(), fix);
        }
    };
    let src = Sources {
        flights: "https://api.flightbyte.dev".into(),
        planes: "https://api.adsb.lol".into(),
        airports: "https://aviationweather.gov".into(),
        faa: "https://nasstatus.faa.gov".into(),
        key: key.secret.to_string(),
    };
    answer(p, daemon.bundle().root(), &src, &ask, stdout, now_ms())
}

fn answer(
    p: &Parsed,
    root: &Path,
    src: &Sources,
    ask: &Ask,
    stdout: Stdout,
    now: u64,
) -> ExecResult {
    let again = format!(
        "run `{TOOL_NAME} flight {}{} {}`",
        ask.carrier, ask.number, ask.date
    );
    if let (Some(name), Some(mut out)) = (flag(p, "watch"), stdout) {
        let name: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
        let memory = root.join("state/flights").join(format!("{name}.json"));
        // A minute at a time by the clock, so a Mac that slept looks as soon as it wakes.
        let mut wait = |ms: u64| {
            let until = now_ms() + ms;
            while now_ms() < until {
                std::thread::sleep(Duration::from_millis(
                    (until - now_ms().min(until)).min(MIN),
                ));
            }
        };
        let ended = watch(src, ask, &memory, &mut out, &mut wait, &now_ms);
        // With its reader gone, the same watch run again says what this one couldn't.
        if ended != Ok(false) {
            let _ = std::fs::remove_file(&memory);
        }
        return match ended {
            Ok(_) => ExecResult::ProtocolDone,
            Err(problem) => {
                let problem = format!("the watch on {} ended: {problem}", ask.name());
                refuse(
                    "watch_ended",
                    problem,
                    format!("{again} to see where it stands"),
                )
            }
        };
    }
    let (summary, due, facts) = match src.flight(ask) {
        Ok((f, _)) if ask.unsure(&f).is_some() => {
            return refuse(
                "which_leg",
                ask.unsure(&f).unwrap_or_default(),
                format!("{again} with --from and --to naming yours"),
            );
        }
        Ok((f, _)) => {
            let mut says = f.says();
            let away = plane_away(src, &mut Told::default(), &f, now);
            if let Some((.., warning)) = plane_warning(&f, away, now) {
                let _ = write!(says, " {warning}");
            } else if let (Some(tail), Some(away)) = (&f.tail, away) {
                let _ = write!(
                    says,
                    " Its plane {tail} is {away:.0} nautical miles from {}. Trips it has to fly first can't be seen, so check the airline's page for those.",
                    f.from.airport
                );
            } else if !f.left() && !f.cancelled() {
                says.push_str(
                    " Where its plane is can't be seen now, so a late one may only show once the airline moves the time.",
                );
            }
            let held = if f.left() { None } else { src.faa(&f, now) };
            for (event, _) in held.into_iter().flatten().filter(|(_, covers)| *covers) {
                let _ = write!(says, " {event}.");
            }
            let over = f.cancelled() || f.landed();
            let due = (!over).then(|| f.due().unwrap_or(now));
            (
                says,
                due,
                json!({"phase": f.phase, "tail": f.tail, "from": f.from.airport, "to": f.to.airport}),
            )
        }
        Err(miss) if miss.unpublished() && ask.day_ms() > now + 24 * HOUR => (
            format!(
                "The airline hasn't published {} yet; flights appear about two days ahead. A watch waits for it.",
                ask.name()
            ),
            Some(ask.day_ms() + 24 * HOUR),
            json!({"phase": "unpublished"}),
        ),
        Err(miss) => {
            let fix = match miss.status {
                404 => format!("check the number and the local departure date, then {again}"),
                401 => format!(
                    "store a working key with `{TOOL_NAME} auth --provider flightbyte --credential-stdin`"
                ),
                0 => format!("{again} again; in a turn that isn't Family the shell has no network"),
                _ => format!("{again} later, or ask the airline"),
            };
            return refuse(
                "flight_not_found",
                format!("{}: {}", ask.name(), miss.says),
                fix,
            );
        }
    };
    let mut out = OutcomeBuilder::done("flight", &summary);
    out.target = Some(AxRef {
        kind: "flight".into(),
        id: ask.name(),
        name: None,
    });
    let mut data = facts;
    let mut says = summary;
    // A day over the watch's own end, so a late flight doesn't outlast it.
    let minutes = due.map(|due| (due.saturating_sub(now) + LOST_AFTER + 24 * HOUR) / MIN);
    if minutes.is_some_and(|minutes| minutes > LONGEST) {
        says.push_str(
            " A watch lasts 30 days at most, so ask again within four weeks of the flight.",
        );
    } else if let Some(minutes) = minutes {
        let mut command = format!(
            "{TOOL_NAME} flight {}{} {}",
            ask.carrier, ask.number, ask.date
        );
        for (name, code) in [("from", &ask.from), ("to", &ask.to)] {
            if let Some(code) = code {
                let _ = write!(command, " --{name} {code}");
            }
        }
        let _ = write!(
            command,
            " --bundle {}",
            shell_word(&root.display().to_string())
        );
        let look = command.clone();
        let _ = write!(command, " --watch {}", random_hex(&OsRng, 4));
        out.next = vec![next_step(
            command.clone(),
            "watch it: run this with the `shell` call in data.watch, adding target_sense and target_conversation_id when the news belongs in a chat",
        )];
        data["watch"] = watch_call(command, &look, &ask.name(), minutes);
        let _ = write!(
            says,
            "\nTo hear about changes, call `shell` with this, adding target_sense and target_conversation_id when the news belongs in a chat:\n{}",
            data["watch"]
        );
    }
    out.data = Some(data);
    ExecResult::Outcome {
        outcome: Box::new(out),
        text: says,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    const DATE: &str = "2027-03-04";
    type Answer = (u16, Value);

    fn at(clock: &str) -> u64 {
        parse_iso8601_utc_ms(&format!("{DATE}T{clock}:00Z")).unwrap()
    }

    fn time(clock: &str) -> Value {
        json!({"utc": format!("{DATE}T{clock}:00.000Z"), "local": format!("{DATE}T{clock}:00.000"), "timezone": "UTC"})
    }

    /// ZZ 12, Tampa to Seattle, an invented flight due out at 12:00 and in at 18:00.
    fn flight(phase: &str, leaves: &str, arrives: &str) -> Value {
        json!({
            "carrierCode": "ZZ", "flightNumber": "12",
            "status": {"phase": phase},
            "departure": {"airport": {"iata": "TPA", "icao": "KTPA"}, "gate": "C4", "terminal": "C",
                "times": {"scheduledGate": time("12:00"), "estimatedGate": time(leaves)}},
            "arrival": {"airport": {"iata": "SEA", "icao": "KSEA"},
                "times": {"scheduledGate": time("18:00"), "estimatedGate": time(arrives)}},
            "equipment": {"tailNumber": "N00ZZ"},
            "alternates": [{"departureIata": "TPA", "arrivalIata": "SEA", "scheduledDepartureLocal": "12:00"}],
        })
    }

    /// Every source on one local server, answering for the time the test's clock shows.
    struct World {
        now: Arc<AtomicU64>,
        src: Sources,
        asked: Arc<Mutex<Vec<String>>>,
        dir: tempfile::TempDir,
    }

    impl World {
        fn new(start: u64, answer: impl Fn(&str, u64) -> Answer + Send + 'static) -> Self {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let base = format!("http://{}", server.server_addr());
            let now = Arc::new(AtomicU64::new(start));
            let asked = Arc::new(Mutex::new(Vec::new()));
            let (clock, log) = (Arc::clone(&now), Arc::clone(&asked));
            std::thread::spawn(move || {
                for request in server.incoming_requests() {
                    let url = request.url().to_string();
                    let (status, body) = answer(&url, clock.load(Ordering::SeqCst));
                    log.lock().unwrap().push(url);
                    let mut reply =
                        tiny_http::Response::from_string(body.to_string()).with_status_code(status);
                    for (name, value) in [
                        ("Retry-After", &body["retryAfterSeconds"]),
                        ("X-RateLimit-Remaining-Month", &body["lookupsLeft"]),
                    ] {
                        if let Some(value) = value.as_u64() {
                            let header = format!("{name}: {value}");
                            reply.add_header(header.parse::<tiny_http::Header>().unwrap());
                        }
                    }
                    let _ = request.respond(reply);
                }
            });
            let src = Sources {
                flights: base.clone(),
                planes: base.clone(),
                airports: base.clone(),
                faa: base,
                key: "synthetic".into(),
            };
            let dir = tempfile::tempdir().unwrap();
            Self {
                now,
                src,
                asked,
                dir,
            }
        }

        /// Watches until it is over, and returns its lines without the flight's name.
        fn watch(&self) -> (Vec<String>, Result<bool, String>) {
            let mut out = Vec::new();
            let ended = self.watch_to(&mut out);
            let lines = String::from_utf8(out).unwrap();
            let lines = lines.lines().map(|l| {
                let said = l.strip_prefix("ZZ12 on 2027-03-04: ");
                said.unwrap().to_string()
            });
            (lines.collect(), ended)
        }

        fn watch_to(&self, out: &mut dyn Write) -> Result<bool, String> {
            watch(
                &self.src,
                &ask(),
                &self.dir.path().join("flights/w.json"),
                out,
                &mut |ms| {
                    self.now.fetch_add(ms, Ordering::SeqCst);
                },
                &|| self.now.load(Ordering::SeqCst),
            )
        }

        fn looks(&self) -> usize {
            let asked = self.asked.lock().unwrap();
            asked.iter().filter(|url| url.starts_with("/v1/")).count()
        }
    }

    fn ask() -> Ask {
        Ask::parse("zz 12", DATE, Some("tpa"), None).unwrap()
    }

    const TAMPA: (f64, f64) = (27.98, -82.53);

    /// Answers for the flight alone: the plane, the airport and the FAA have nothing to say.
    fn only(url: &str, flight: impl FnOnce() -> Value) -> Answer {
        match url {
            _ if url.starts_with("/v1/") => (200, flight()),
            _ if url.starts_with("/v2/") => (200, json!({"ac": []})),
            _ => (200, json!([])),
        }
    }

    #[test]
    fn a_quiet_flight_says_only_that_it_left_and_landed() {
        let day_before = at("00:00") - 12 * HOUR;
        let w = World::new(day_before, |url, now| {
            only(url, || {
                let phase = match now {
                    n if n < at("12:03") => "scheduled",
                    n if n < at("17:50") => "en_route",
                    _ => "arrived",
                };
                let mut f = flight(phase, "12:05", "17:55");
                if now > at("18:05") {
                    f["arrival"]["baggage"] = json!("7");
                }
                f
            })
        });
        let (lines, ended) = w.watch();
        assert_eq!(ended, Ok(true));
        assert_eq!(
            lines,
            [
                "Left TPA at 12:05 UTC, arrives 17:55 UTC.",
                "Landed: at SEA 17:55 UTC (scheduled 18:00 UTC).",
                "Bags at 7."
            ]
        );
        assert!(w.looks() <= 30, "{} lookups", w.looks());
    }

    #[test]
    fn a_watch_ends_quietly_once_its_reader_has_gone_and_says_any_other_failed_write() {
        // It has landed, which is said at once, and no bag belt is known yet.
        let landed = || {
            World::new(at("18:00"), |url, _| {
                only(url, || flight("arrived", "12:05", "17:55"))
            })
        };
        let (read, mut write) = std::io::pipe().unwrap();
        drop(read);
        let w = landed();
        assert_eq!(w.watch_to(&mut write), Ok(false));
        assert_eq!(w.looks(), 1);
        let mut full: &mut [u8] = &mut [];
        assert!(landed().watch_to(&mut full).is_err());
    }

    /// The lines, and when each plane line came, for a flight FlightByte is slow about.
    fn plane_flight(
        tail: Option<&'static str>,
        callsign: &'static str,
        up: &'static str,
        down: &'static str,
    ) -> (Vec<String>, World) {
        let w = World::new(at("11:00"), move |url, now| {
            let tampa = json!({"lat": TAMPA.0, "lon": TAMPA.1});
            let seattle = json!({"lat": 47.45, "lon": -122.31});
            if url.starts_with("/api/data/airport") {
                let here = if url.contains("KTPA") { tampa } else { seattle };
                return (200, json!([here]));
            }
            if url.starts_with("/v2/") {
                let mut plane = if now < at("15:00") { tampa } else { seattle };
                let flying = now >= at(up) && now < at(down);
                plane["alt_baro"] = if flying { json!(900) } else { json!("ground") };
                plane["gs"] = json!(if flying { 140.0 } else { 9.0 });
                plane["flight"] = json!(format!("{callsign} "));
                return (200, json!({"ac": [plane]}));
            }
            only(url, || {
                let phase = match now {
                    n if n >= at(down) + 14 * MIN => "landed",
                    n if n >= at(up) + 14 * MIN => "en_route",
                    _ => "scheduled",
                };
                let mut f = flight(phase, "12:00", "18:00");
                f["carrier"] = json!({"icao": "ZZZ"});
                f["equipment"]["tailNumber"] = json!(tail);
                f
            })
        });
        let (lines, ended) = w.watch();
        ended.unwrap();
        (lines, w)
    }

    #[test]
    fn taking_off_and_landing_are_said_as_the_plane_does_them_and_only_once() {
        let took = "Its plane (N00ZZ) just took off from TPA, arrives 18:00 UTC.";
        let landed = "Its plane (N00ZZ) just landed at SEA.";
        // Its own number, the same flown by another airline, or letters that say nothing.
        for callsign in ["ZZZ12", "YYY12", "ZZZ85V"] {
            let (lines, w) = plane_flight(Some("N00ZZ"), callsign, "12:16", "17:41");
            assert_eq!(lines, [took, landed], "{callsign}");
            assert!(w.looks() <= 26, "{} lookups", w.looks());
        }
        // Without a tail its callsign finds it.
        let (lines, w) = plane_flight(None, "ZZZ12", "12:16", "17:41");
        let bare = [took, landed].map(|l| l.replace(" (N00ZZ)", ""));
        assert_eq!(lines, bare);
        let asked = w.asked.lock().unwrap();
        assert!(asked.iter().any(|url| url == "/v2/callsign/ZZZ12"));
        let planes = asked.iter().filter(|url| url.starts_with("/v2/")).count();
        assert!(planes < 120, "{planes} looks at the plane");
    }

    #[test]
    fn a_plane_on_another_flight_says_nothing() {
        for callsign in ["ZZZ77", "YYY77"] {
            let (lines, _) = plane_flight(Some("N00ZZ"), callsign, "12:16", "17:41");
            assert!(lines[0].starts_with("Left TPA"), "{lines:?}");
            assert!(lines[1].starts_with("Landed: at SEA"), "{lines:?}");
            assert_eq!(lines.len(), 2);
        }
    }

    #[test]
    fn a_plane_source_that_says_wait_is_left_alone_that_long() {
        let w = World::new(at("11:00"), |url, now| {
            if url.starts_with("/v2/reg") && now >= at("11:50") {
                return (429, json!({"retryAfterSeconds": 10 * 3600}));
            }
            only(url, || {
                let phase = match now {
                    n if n >= at("17:41") => "landed",
                    n if n >= at("12:16") => "en_route",
                    _ => "scheduled",
                };
                flight(phase, "12:00", "18:00")
            })
        });
        let (lines, ended) = w.watch();
        ended.unwrap();
        assert!(lines[1].starts_with("Landed: at SEA"), "{lines:?}");
        let asked = w.asked.lock().unwrap();
        let planes = asked.iter().filter(|url| url.starts_with("/v2/")).count();
        // One a look until it leaves, and the one that was refused.
        assert!(planes < 10, "{planes} looks at the plane");
    }

    #[test]
    fn a_delayed_flight_is_looked_at_from_its_new_time() {
        let mut delayed = Flight::read(&flight("scheduled", "16:00", "22:00"), DATE);
        let told = Told::default();
        assert_eq!(plane_from(&told, &delayed, at("12:00")), Some(at("15:50")));
        delayed.phase = "cancelled".into();
        assert_eq!(plane_from(&told, &delayed, at("12:00")), None);
    }

    #[test]
    fn a_plane_still_coming_in_has_not_taken_off() {
        let mut told = Told {
            origin: Some(TAMPA),
            ..Told::default()
        };
        let f = Flight::read(&flight("scheduled", "12:00", "18:00"), DATE);
        let w = World::new(at("11:55"), |_, _| (404, json!({})));
        let mut look = |height: Value| {
            let ac = json!({"lat": TAMPA.0, "lon": TAMPA.1, "alt_baro": height, "gs": 140.0, "flight": "ZZZ12"});
            let plane = Plane::read(&json!({"ac": [ac]})).unwrap();
            plane_news(&mut told, &f, &plane, &w.src, at("11:55"))
        };
        assert_eq!(look(json!(700)), None);
        assert_eq!(look(Value::Null), None);
        assert_eq!(look(json!("ground")), None);
        assert!(look(json!(700)).unwrap().contains("just took off from TPA"));
        // Swapped for one still in the air, after the first was seen on the ground.
        let f = Flight {
            tail: Some("N11ZZ".into()),
            ..f
        };
        (told.up, told.left) = (None, false);
        told.on_ground = Some(("reg/N00ZZ".into(), at("11:55")));
        let ac = json!({"lat": TAMPA.0, "lon": TAMPA.1, "alt_baro": 700, "gs": 140.0, "flight": "ZZZ12"});
        let coming_in = Plane::read(&json!({"ac": [ac]})).unwrap();
        assert_eq!(
            plane_news(&mut told, &f, &coming_in, &w.src, at("11:56")),
            None
        );
    }

    #[test]
    fn a_plane_counts_only_seen_just_before_nearby_and_saying_a_flight() {
        let mut f = Flight::read(&flight("scheduled", "12:00", "18:00"), DATE);
        f.callsign = ("ZZZ".into(), "12".into());
        let w = World::new(at("12:00"), |_, _| (404, json!({})));
        let see = |told: &mut Told, f: &Flight, flight: &str, height: Value, lat: f64, now| {
            let ac = json!({"lat": lat, "lon": TAMPA.1, "alt_baro": height, "gs": 140.0, "flight": flight});
            let plane = Plane::read(&json!({"ac": [ac]})).unwrap();
            plane_news(told, f, &plane, &w.src, at(now))
        };
        let parked = || Told {
            origin: Some(TAMPA),
            destination: Some(TAMPA),
            on_ground: Some(("reg/N00ZZ".into(), at("12:00"))),
            ..Told::default()
        };
        let blip = json!({"ac": [{"lat": TAMPA.0, "lon": TAMPA.1, "alt_baro": -325, "gs": 0.0}]});
        assert_eq!(Plane::read(&blip).unwrap().on_ground, None);
        // (callsign, latitude, when): said nothing, back from another trip, or far off already.
        let mut told = parked();
        assert_eq!(
            see(&mut told, &f, "", json!("ground"), TAMPA.0, "12:01"),
            None
        );
        assert!(see(&mut told, &f, "ZZZ12", json!(900), TAMPA.0, "12:02").is_some());
        for (flight, lat, now) in [
            ("", TAMPA.0, "12:02"),
            ("ZZZ85V", TAMPA.0, "12:30"),
            ("ZZZ12", 30.0, "12:02"),
        ] {
            assert_eq!(see(&mut parked(), &f, flight, json!(900), lat, now), None);
        }
        let mut told = parked();
        assert_eq!(
            see(&mut told, &f, "ZZZ77", json!("ground"), TAMPA.0, "12:01"),
            None
        );
        assert_eq!(
            see(&mut told, &f, "ZZZ85V", json!(900), TAMPA.0, "12:02"),
            None
        );
        let mut told = parked();
        assert!(see(&mut told, &f, "ZZZ85V", json!(900), TAMPA.0, "12:02").is_some());
        // Another plane named halfway, parked at the destination.
        f.tail = Some("N11ZZ".into());
        assert_eq!(
            see(&mut told, &f, "ZZZ12", json!("ground"), TAMPA.0, "17:30"),
            None
        );
    }

    #[test]
    fn after_a_return_to_the_gate_the_new_time_and_gate_are_news() {
        // Said to have left by the airline, or seen taking off.
        for up in [None, Some("reg/N00ZZ".to_string())] {
            let mut told = Told::default();
            let say = |told: &mut Told, phase, leaves, gate: &str, now| {
                let mut f = flight(phase, leaves, "18:00");
                f["departure"]["gate"] = json!(gate);
                news(told, &Flight::read(&f, DATE), None, None, at(now))
            };
            say(&mut told, "scheduled", "12:00", "C4", "11:45");
            (told.left, told.left_at, told.up) = (true, at("12:02"), up);
            // FlightByte is slow to say so: nothing yet.
            let none: [String; 0] = [];
            assert_eq!(say(&mut told, "scheduled", "12:00", "C4", "12:05"), none);
            // A delay that grows in small steps is never far ahead of the look that finds it.
            assert_eq!(say(&mut told, "scheduled", "12:10", "C4", "12:06"), none);
            let lines = say(&mut told, "scheduled", "12:25", "D2", "12:20");
            assert!(lines[0].starts_with("Now leaves 12:25 UTC"), "{lines:?}");
            assert!(lines[1].starts_with("Gate D2"), "{lines:?}");
            let lines = say(&mut told, "departed", "12:25", "D2", "12:35");
            assert!(lines[0].starts_with("Left TPA"), "{lines:?}");
        }
    }

    #[test]
    fn bags_are_said_after_a_landing_seen_before_the_airline_says_so() {
        let mut told = Told {
            left: true,
            landed_ms: Some(at("17:41")),
            ..Told::default()
        };
        let mut f = flight("en_route", "12:00", "18:00");
        f["arrival"]["baggage"] = json!("7");
        let lines = news(&mut told, &Flight::read(&f, DATE), None, None, at("17:50"));
        assert_eq!(lines, ["Bags at 7."]);
    }

    #[test]
    fn a_delay_that_keeps_growing_leaves_most_looks_at_the_plane_unspent() {
        // Parked here, or flying other trips.
        for height in [json!("ground"), json!(30_000)] {
            let w = World::new(at("11:00"), move |url, now| {
                if url.starts_with("/v2/") {
                    let ac = json!({"lat": TAMPA.0, "lon": TAMPA.1, "alt_baro": height, "gs": if height == "ground" { 0.0 } else { 450.0 }, "flight": "ZZZ12"});
                    return (200, json!({"ac": [ac]}));
                }
                if url.starts_with("/api/data/airport") {
                    return (200, json!([{"lat": TAMPA.0, "lon": TAMPA.1}]));
                }
                only(url, || {
                    if now >= at("20:00") {
                        return flight("cancelled", "12:00", "18:00");
                    }
                    let mut f = flight("scheduled", "12:00", "18:00");
                    let ms = now + 5 * MIN;
                    f["departure"]["times"]["estimatedGate"]["utc"] = json!(format_iso8601_utc(ms));
                    f
                })
            });
            w.watch().1.unwrap();
            let asked = w.asked.lock().unwrap();
            let planes = asked.iter().filter(|url| url.starts_with("/v2/")).count();
            assert!(planes < 200, "{planes} looks at the plane");
        }
    }

    #[test]
    fn a_plane_only_heard_parked_at_the_destination_has_not_landed() {
        let f = Flight::read(&flight("en_route", "12:00", "18:00"), DATE);
        let w = World::new(at("17:30"), |_, _| (404, json!({})));
        let mut told = Told {
            destination: Some(TAMPA),
            left: true,
            ..Told::default()
        };
        let mut look = |height: Value| {
            let ac = json!({"lat": TAMPA.0, "lon": TAMPA.1, "alt_baro": height, "gs": 140.0, "flight": "ZZZ12"});
            let plane = Plane::read(&json!({"ac": [ac]})).unwrap();
            plane_news(&mut told, &f, &plane, &w.src, at("17:30"))
        };
        assert_eq!(look(json!("ground")), None);
        // Its takeoff was missed, but it's heard coming down.
        assert_eq!(look(json!(900)), None);
        assert_eq!(
            look(json!("ground")).unwrap(),
            "Its plane (N00ZZ) just landed at SEA."
        );
    }

    #[test]
    fn a_delay_and_a_gate_are_said_once_and_small_moves_add_up() {
        let w = World::new(at("08:00"), |url, now| {
            only(url, || match now {
                n if n < at("08:30") => flight("scheduled", "12:00", "18:00"),
                n if n < at("09:30") => flight("scheduled", "12:10", "18:10"),
                n if n < at("10:00") => flight("scheduled", "12:20", "18:20"),
                n if n < at("12:20") => {
                    let mut f = flight("scheduled", "12:20", "18:20");
                    f["departure"]["gate"] = json!("C9");
                    f
                }
                _ => flight("cancelled", "12:20", "18:20"),
            })
        });
        assert_eq!(
            w.watch().0,
            [
                "Now leaves 12:20 UTC (was 12:00 UTC), arrives 18:20 UTC (was 18:00 UTC).",
                "Gate C9 (was C4).",
                "ZZ12 TPA to SEA is cancelled. This watch stops here."
            ]
        );
    }

    /// What the watch says after warning of N00ZZ, over Denver, when `tail` is its plane from
    /// 11:00, at `spot` if it can be seen. Cancelled at 12:20.
    fn after_warning(tail: &'static str, spot: Option<(f64, f64)>) -> Vec<String> {
        let w = World::new(at("10:00"), move |url, now| {
            let old = Some((39.86, -104.67));
            let place =
                |spot: Option<(f64, f64)>| spot.map(|(lat, lon)| json!({"lat": lat, "lon": lon}));
            if url.starts_with("/v2/reg/") {
                let seen = place(if now < at("11:00") { old } else { spot });
                return (200, json!({"ac": seen.into_iter().collect::<Vec<_>>()}));
            }
            if url.starts_with("/api/data/airport") {
                return (200, json!([place(Some(TAMPA))]));
            }
            only(url, || {
                let over = now >= at("12:20");
                let mut f = flight(
                    if over { "cancelled" } else { "scheduled" },
                    "12:00",
                    "18:00",
                );
                if now >= at("11:00") {
                    f["equipment"]["tailNumber"] = json!(tail);
                }
                f
            })
        });
        let (mut lines, _) = w.watch();
        assert!(lines.pop().unwrap().contains("is cancelled"));
        let first = lines.remove(0);
        assert!(
            first.starts_with("FlightByte says its plane is N00ZZ, still 13"),
            "{first}"
        );
        // FlightByte may not know yet of a swap the airline shows.
        assert!(first.contains(
            "If the airline shows another plane, ignore this. The airline still says 12:00 UTC"
        ));
        let asked = w.asked.lock().unwrap();
        let airports = asked.iter().filter(|u| u.contains("airport?")).count();
        assert_eq!(airports, 1, "the airport doesn't move");
        lines
    }

    #[test]
    fn a_late_plane_warning_lasts_only_as_long_as_that_plane_is_late() {
        let swapped = "Over: the warning about plane N00ZZ; it's N01ZZ now. Leaves 12:00 UTC.";
        // At the airport already, and not late there past the flight's own time.
        assert_eq!(after_warning("N01ZZ", Some(TAMPA)), [swapped]);
        // Parked, or not known where.
        assert_eq!(after_warning("N01ZZ", None), [swapped]);
        let lines = after_warning("N01ZZ", Some((47.45, -122.31)));
        assert!(
            lines[0].starts_with("FlightByte says its plane is N01ZZ, still 2"),
            "{lines:?}"
        );
        // The same plane, there after all, or out of sight.
        assert_eq!(
            after_warning("N00ZZ", Some(TAMPA)),
            ["Over: the warning about plane N00ZZ. Leaves 12:00 UTC."]
        );
        assert!(after_warning("N00ZZ", None).is_empty());
    }

    #[test]
    fn the_faa_counts_only_where_it_holds_this_flight() {
        let w = World::new(at("10:00"), |url, now| match url {
            "/api/airport-events" if now < at("11:00") => (
                200,
                json!([
                    {"airportId": "SEA", "groundDelay": {"endTime": format!("{DATE}T13:00:00Z")}},
                    // Holds flights to Tampa, which this one leaves.
                    {"airportId": "TPA", "groundStop": {"endTime": null}},
                    {"airportId": "TPA", "departureDelay": null},
                ]),
            ),
            _ => only(url, || {
                let phase = if now < at("11:30") {
                    "scheduled"
                } else {
                    "cancelled"
                };
                flight(phase, "12:00", "18:00")
            }),
        });
        assert_eq!(
            w.watch().0[..2],
            [
                "The FAA is holding back flights to SEA, so it may leave late. The airline says 12:00 UTC.",
                "Over: \"The FAA is holding back flights to SEA\". Leaves 12:00 UTC."
            ]
        );
    }

    #[test]
    fn a_diversion_is_followed_until_it_gets_there() {
        let w = World::new(at("17:00"), |url, now| {
            only(url, || {
                let mut f = flight("en_route", "12:00", "18:00");
                if now >= at("17:20") {
                    f["status"]["phase"] = json!("diverted");
                    f["diverted"] = json!({"airport": {"iata": "PDX"}});
                }
                if now >= at("21:00") {
                    f["arrival"]["times"]["actualGate"] = time("20:50");
                    f["arrival"]["baggage"] = json!("3");
                }
                f
            })
        });
        assert_eq!(
            w.watch().0,
            [
                "Diverted to PDX instead of SEA. Watching where it goes next.",
                "Landed: at SEA 20:50 UTC (scheduled 18:00 UTC).",
                "Bags at 3."
            ]
        );
    }

    #[test]
    fn a_watch_waits_for_a_flight_not_published_yet() {
        let w = World::new(at("00:00") - 120 * HOUR, |url, now| {
            if url.starts_with("/v1/") && now < at("00:00") - 40 * HOUR {
                return (404, json!({"message": "No ZZ12 operating on 2027-03-04."}));
            }
            only(url, || {
                let phase = if now < at("06:00") {
                    "scheduled"
                } else {
                    "cancelled"
                };
                flight(phase, "12:00", "18:00")
            })
        });
        let (lines, _) = w.watch();
        assert_eq!(
            lines[0],
            "The airline has published it. ZZ12 TPA to SEA: leaves 12:00 UTC, gate C4; arrives 18:00 UTC."
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
    }

    #[test]
    fn going_blind_and_seeing_again_are_each_said_once() {
        let w = World::new(at("08:00"), |url, now| {
            if url.starts_with("/v1/") && (at("08:20")..at("09:30")).contains(&now) {
                return (502, json!({"message": "Upstream is down."}));
            }
            only(url, || {
                let phase = if now < at("11:00") {
                    "scheduled"
                } else {
                    "cancelled"
                };
                flight(phase, "12:00", "18:00")
            })
        });
        let (lines, _) = w.watch();
        assert!(
            lines[0].starts_with("Can't see it: Upstream is down. Looking"),
            "{lines:?}"
        );
        assert!(lines[1].starts_with("Seeing it again. ZZ12 TPA to SEA: leaves 12:00 UTC"));
        assert_eq!(lines.len(), 3, "{lines:?}");
    }

    #[test]
    fn a_failed_look_near_arrival_doesnt_end_the_watch() {
        let w = World::new(at("17:40"), |url, now| {
            if url.starts_with("/v1/") && (at("17:50")..at("18:15")).contains(&now) {
                return (502, json!({"message": "Upstream is down."}));
            }
            only(url, || {
                let phase = if now < at("18:15") {
                    "en_route"
                } else {
                    "landed"
                };
                let mut f = flight(phase, "12:00", "18:00");
                f["arrival"]["baggage"] = json!("7");
                f
            })
        });
        let (lines, ended) = w.watch();
        assert_eq!(ended, Ok(true));
        assert_eq!(lines, ["Landed: at SEA 18:00 UTC.", "Bags at 7."]);
    }

    #[test]
    fn a_warning_is_said_again_when_the_plane_gets_later_and_an_faa_stop_stays_until_it_lifts() {
        let f = Flight::read(&flight("scheduled", "12:00", "18:00"), DATE);
        let mut told = Told {
            leaves: f.from.best.clone(),
            arrives: f.to.best.clone(),
            gate: f.from.gate.clone(),
            ..Told::default()
        };
        let far = Some(1000.0);
        let stop = |covers| Some(vec![("The FAA stopped flights to SEA".to_string(), covers)]);
        assert_eq!(news(&mut told, &f, far, stop(true), at("10:00")).len(), 2);
        assert!(news(&mut told, &f, far, stop(false), at("10:05")).is_empty());
        assert_eq!(news(&mut told, &f, far, stop(false), at("11:05")).len(), 1);
        assert_eq!(
            news(&mut told, &f, far, Some(vec![]), at("11:05")),
            ["Over: \"The FAA stopped flights to SEA\". Leaves 12:00 UTC."]
        );
    }

    #[test]
    fn a_watch_never_picks_a_leg_itself() {
        let w = World::new(at("00:00") - 120 * HOUR, |url, now| {
            if now < at("00:00") - 40 * HOUR {
                return (404, json!({"message": "No ZZ12 operating on 2027-03-04."}));
            }
            only(url, || {
                let mut f = flight("scheduled", "12:00", "18:00");
                let leg = json!({"departureIata": "TPA", "arrivalIata": "ANC", "scheduledDepartureLocal": "19:30"});
                f["alternates"].as_array_mut().unwrap().push(leg);
                f
            })
        });
        let (lines, ended) = w.watch();
        assert!(lines.is_empty(), "{lines:?}");
        assert!(
            ended
                .unwrap_err()
                .contains("TPA-SEA at 12:00, TPA-ANC at 19:30")
        );
    }

    #[test]
    fn lookups_that_come_back_too_late_end_the_watch() {
        let w = World::new(at("08:00"), |url, now| {
            if now >= at("08:20") {
                let body = json!({"message": "Quota exceeded for the current month window (120/120).", "retryAfterSeconds": 900_000});
                return (429, body);
            }
            only(url, || flight("scheduled", "12:00", "18:00"))
        });
        let (lines, ended) = w.watch();
        assert!(lines.is_empty(), "{lines:?}");
        assert!(ended.unwrap_err().contains("over before the next look"));
    }

    #[test]
    fn few_lookups_left_are_said_once_and_spread_out() {
        let day_before = at("00:00") - 12 * HOUR;
        let looks = |left: u64| {
            let w = World::new(day_before, move |url, now| {
                only(url, || {
                    let phase = if now < at("12:00") {
                        "scheduled"
                    } else {
                        "cancelled"
                    };
                    let mut f = flight(phase, "12:00", "18:00");
                    f["lookupsLeft"] = json!(left);
                    f
                })
            });
            (w.watch().0, w.looks())
        };
        let ((plenty, usual), (few, slowed)) = (looks(80), looks(29));
        assert_eq!(plenty.len(), 1, "{plenty:?}");
        assert_eq!(
            few[0],
            "Only 29 FlightByte lookups are left this month, so looking half as often."
        );
        assert_eq!(few.len(), 2, "{few:?}");
        assert!(slowed < usual, "{slowed} against {usual}");
    }

    #[test]
    fn a_flight_that_never_lands_ends_as_lost() {
        let w = World::new(at("17:00"), |url, _| {
            only(url, || flight("en_route", "12:00", "18:00"))
        });
        let (lines, ended) = w.watch();
        assert_eq!(ended, Ok(true));
        assert_eq!(
            lines,
            ["Lost track of it: it never showed as landed. Ask the airline."]
        );
    }

    #[test]
    fn a_restarted_watch_goes_on_from_what_it_said() {
        let w = World::new(at("11:00"), |url, now| {
            only(url, || {
                let phase = if now < at("11:10") {
                    "scheduled"
                } else {
                    "cancelled"
                };
                flight(phase, "13:00", "19:00")
            })
        });
        let memory = w.dir.path().join("flights/w.json");
        std::fs::create_dir_all(memory.parent().unwrap()).unwrap();
        let told = Told {
            leaves: Some(When {
                ms: at("12:00"),
                says: "12:00 UTC".into(),
            }),
            gate: Some("C4".into()),
            ..Told::default()
        };
        std::fs::write(&memory, serde_json::to_vec(&told).unwrap()).unwrap();
        let (lines, _) = w.watch();
        assert_eq!(
            lines[0],
            "Now leaves 13:00 UTC (was 12:00 UTC), arrives 19:00 UTC."
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
    }

    /// What `ouro-v2 flight` with `words` answers: its text, and its data or its refusal's code.
    fn look(w: &World, words: &[&str]) -> (String, Value) {
        let words: Vec<String> = [&["flight", "ZZ12", DATE], words]
            .concat()
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let p = crate::parse(&words).unwrap_or_else(|_| panic!("{words:?}"));
        let ask = Ask::parse("ZZ12", DATE, flag(&p, "from"), flag(&p, "to")).unwrap();
        let ExecResult::Outcome { outcome, text } = answer(
            &p,
            Path::new("/me.ouro"),
            &w.src,
            &ask,
            None,
            w.now.load(Ordering::SeqCst),
        ) else {
            panic!("no outcome");
        };
        let code = outcome.error.map(|e| json!(e.code));
        (text, code.or(outcome.data).unwrap())
    }

    #[test]
    fn a_look_says_where_it_stands_and_gives_the_whole_call_that_watches() {
        let w = World::new(at("08:00"), |url, _| {
            only(url, || flight("scheduled", "12:40", "18:40"))
        });
        let (text, data) = look(&w, &["--from", "TPA"]);
        assert!(text.starts_with("ZZ12 TPA to SEA: leaves 12:40 UTC (scheduled 12:00 UTC), gate C4; arrives 18:40 UTC (scheduled 18:00 UTC). Where its plane is can't be seen now, so"), "{text}");
        let command = data["watch"]["command"].as_str().unwrap();
        assert!(
            command.starts_with("ouro-v2 flight ZZ12 2027-03-04 --from TPA --bundle "),
            "{command}"
        );
        assert!(command.contains(" --bundle /me.ouro --watch "), "{command}");
        assert_eq!(data["watch"]["wake_on"], "line");
        assert_eq!(data["watch"]["max_wakes"], 100);
        assert!(text.contains(&data["watch"].to_string()), "{text}");
    }

    #[test]
    fn a_look_says_a_plane_nearby_may_have_other_trips_first() {
        let w = World::new(at("08:00"), |url, _| {
            let tampa = json!({"lat": TAMPA.0, "lon": TAMPA.1});
            if url.starts_with("/v2/reg/") {
                return (200, json!({"ac": [tampa]}));
            }
            if url.starts_with("/api/data/airport") {
                return (200, json!([tampa]));
            }
            only(url, || flight("scheduled", "12:00", "18:00"))
        });
        let (text, _) = look(&w, &[]);
        assert!(text.contains(" Its plane N00ZZ is 0 nautical miles from TPA. Trips it has to fly first can't be seen"), "{text}");
    }

    #[test]
    fn a_number_with_two_legs_is_refused_until_one_is_named() {
        let w = World::new(at("08:00"), |url, _| {
            only(url, || {
                let mut f = flight("scheduled", "12:00", "18:00");
                let leg = json!({"departureIata": "SEA", "arrivalIata": "ANC", "scheduledDepartureLocal": "19:30"});
                f["alternates"].as_array_mut().unwrap().push(leg);
                f
            })
        });
        let (text, code) = look(&w, &[]);
        assert_eq!(code, "which_leg");
        assert!(
            text.contains("TPA-SEA at 12:00, SEA-ANC at 19:30"),
            "{text}"
        );
        assert!(
            look(&w, &["--from", "TPA"])
                .0
                .starts_with("ZZ12 TPA to SEA")
        );
    }

    #[test]
    fn a_finished_flight_has_no_watch_and_an_unknown_one_is_refused() {
        let w = World::new(at("08:00"), |url, _| {
            if url.contains("origin=XXX") {
                return (
                    404,
                    json!({"message": "ZZ12 on 2027-03-04 has no leg matching origin=XXX. Available: TPA-SEA."}),
                );
            }
            only(url, || flight("cancelled", "12:00", "18:00"))
        });
        let (text, data) = look(&w, &[]);
        assert_eq!(text, "ZZ12 TPA to SEA is cancelled.");
        assert!(data["watch"].is_null());
        let (text, code) = look(&w, &["--from", "XXX"]);
        assert_eq!(code, "flight_not_found");
        assert!(text.contains("Available: TPA-SEA"), "{text}");
    }

    #[test]
    fn only_a_flight_number_a_date_and_airports_are_taken() {
        for (flight, carrier, number) in [
            ("XY123", "XY", "123"),
            ("3u 8", "3U", "8"),
            ("ASA342", "ASA", "342"),
        ] {
            let ask = Ask::parse(flight, DATE, None, None).unwrap();
            assert_eq!(
                (ask.carrier.as_str(), ask.number.as_str()),
                (carrier, number)
            );
        }
        for (flight, date, from) in [
            ("AS", DATE, None),
            ("342", DATE, None),
            ("AS/342", DATE, None),
            ("XY123", "tomorrow", None),
            ("XY123", "2027-02-30", None),
            ("XY123", DATE, Some("S&A")),
        ] {
            assert!(
                Ask::parse(flight, date, from, None).is_err(),
                "{flight} {date}"
            );
        }
    }
}
