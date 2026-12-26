//! Data from a server that a config names: what to ask for, and which part of the time is there already.
//!
//! Every answer is kept as if it was a file. Together they are read like files that were joined, so all that
//! works for files works here, too.

use crate::{
    config::{self, Choices, Config, SourceConfig},
    doc::{Doc, Open, Range},
    load::{Failure, Input},
    par,
    stream::Address,
    time::{self, DAY, SEC},
};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use web_time::{Instant, SystemTime};

/// What is loaded at once unless the config says otherwise.
const SPAN: i64 = DAY;
/// Answers without rows after which nothing more is expected in that direction.
const QUIET: u8 = 3;

pub type Values = BTreeMap<String, String>;

// ---------------------------------------------------------------- templates

#[derive(Debug, PartialEq)]
enum Piece<'a> {
    Text(&'a str),
    /// `{name}` or `{name:form}`.
    Slot(&'a str, &'a str),
}

/// Braces around anything but a name are plain text, as in JSON.
fn pieces(template: &str) -> Vec<Piece<'_>> {
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-');
    let (mut out, mut text, mut at) = (Vec::new(), 0, 0);
    while let Some(open) = template[at..].find('{').map(|i| at + i) {
        at = open + 1;
        let Some(close) = template[at..].find('}').map(|i| at + i) else { break };
        let (name, form) = template[at..close].split_once(':').unwrap_or((&template[at..close], ""));
        if word(name) && (form.is_empty() || word(form)) {
            if text < open {
                out.push(Piece::Text(&template[text..open]));
            }
            out.push(Piece::Slot(name, form));
            (text, at) = (close + 1, close + 1);
        }
    }
    if text < template.len() {
        out.push(Piece::Text(&template[text..]));
    }
    out
}

fn slots(template: &str) -> impl Iterator<Item = (&str, &str)> {
    pieces(template).into_iter().filter_map(|p| if let Piece::Slot(n, f) = p { Some((n, f)) } else { None })
}

/// The scheme, host and port of an address.
pub fn origin(url: &str) -> Option<&str> {
    let host = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let end = url.len() - host.len() + host.find(['/', '?', '#']).unwrap_or(host.len());
    Some(&url[..end]).filter(|o| !o.ends_with('/'))
}

/// The choices, each after those that its list depends on.
pub fn order(source: &SourceConfig) -> Result<Vec<&String>, String> {
    let mut out: Vec<&String> = Vec::new();
    while out.len() < source.choices.len() {
        let ready = |c: &Choices| match c {
            Choices::List(_) => true,
            Choices::Fetched { url, .. } => slots(url).all(|(n, _)| n == "secret" || out.iter().any(|o| *o == n)),
        };
        let next = source.choices.iter().find(|(name, c)| !out.contains(name) && ready(c));
        out.push(next.ok_or("the lists of [source.choices] depend on each other")?.0);
    }
    Ok(out)
}

/// The live stream that a source is, if it is no server that answers with tables.
pub fn stream(source: &SourceConfig) -> Option<Result<Address, String>> {
    let found = source.url.iter().find_map(|u| Address::parse(u))?;
    let plain = SourceConfig { url: source.url.clone(), ..Default::default() };
    Some(match found {
        Ok(Address::Input) => Err("the standard input goes on the command line".into()),
        Ok(_) if source.url.len() > 1 || *source != plain => Err("a live stream has one `url` and nothing else".into()),
        found => found,
    })
}

/// Finds mistakes, so that they do not surface only when something is asked of the server.
pub fn check(source: &SourceConfig) -> Result<(), String> {
    if let Some(found) = stream(source) {
        return found.map(|_| ());
    }
    let lists =
        source.choices.values().filter_map(|c| if let Choices::Fetched { url, .. } = c { Some(url) } else { None });
    let asked = source.url.iter().chain(&source.latest);
    let first = source.url.first().ok_or("it needs a `url`")?;
    for url in asked.clone().chain(lists.clone()) {
        let of = origin(url).ok_or_else(|| format!("“{url}” has to begin with http:// or https:// and a server"))?;
        // What is secret must not go anywhere else.
        if slots(of).next().is_some() || of.contains('@') || Some(of) != origin(first) {
            return Err("all addresses have to be on the same server, which is written out".into());
        }
    }
    let timed = asked.chain(&source.body);
    for (template, timed) in timed.map(|t| (t, true)).chain(lists.chain(source.headers.values()).map(|t| (t, false))) {
        for (name, form) in slots(template) {
            let known = match (name, form) {
                ("from" | "to", "" | "s" | "ms" | "us" | "ns") => timed,
                ("secret", form) => !form.is_empty(),
                (name, form) => form.is_empty() && source.choices.contains_key(name),
            };
            if !known {
                let form = if form.is_empty() { String::new() } else { format!(":{form}") };
                return Err(format!("nothing is known about {{{name}{form}}}"));
            }
        }
    }
    if let Some(name) = source.choices.keys().find(|n| ["from", "to", "secret"].contains(&n.as_str())) {
        return Err(format!("a choice cannot be called “{name}”"));
    }
    if source.span.is_some_and(|s| s.0 <= 0) {
        return Err("`span` has to be longer than nothing".into());
    }
    order(source).map(|_| ())
}

/// What has to be known for the list of a choice: whether it is a secret, and its name.
pub fn needs(url: &str) -> Vec<(bool, String)> {
    slots(url).map(|(name, form)| if name == "secret" { (true, form.into()) } else { (false, name.into()) }).collect()
}

/// The names of what the user has to provide once, such as a token.
pub fn secrets(source: &SourceConfig) -> Vec<String> {
    let lists =
        source.choices.values().filter_map(|c| if let Choices::Fetched { url, .. } = c { Some(url) } else { None });
    let all = source.url.iter().chain(&source.latest).chain(&source.body).chain(source.headers.values()).chain(lists);
    let mut names: Vec<String> = all.flat_map(|t| slots(t)).filter(|s| s.0 == "secret").map(|s| s.1.into()).collect();
    names.sort();
    names.dedup();
    names
}

/// How a value is written into a template.
#[derive(Clone, Copy, PartialEq)]
enum Within {
    Url,
    Json,
    Plain,
}

fn percent(out: &mut String, c: char) {
    c.encode_utf8(&mut [0; 4]).bytes().for_each(|b| *out += &format!("%{b:02X}"));
}

/// A point in time. The start is rounded down and the end up, so that nothing is left out.
fn moment(ns: i64, form: &str, up: bool) -> String {
    let whole = |unit: i64| if up { -(-ns).div_euclid(unit) } else { ns.div_euclid(unit) };
    match form {
        "s" => whole(SEC).to_string(),
        "ms" => whole(SEC / 1000).to_string(),
        "us" => whole(1000).to_string(),
        "ns" => ns.to_string(),
        _ => {
            let ms = whole(SEC / 1000);
            let (y, m, d) = time::civil_from_days(ms.div_euclid(86_400_000));
            let ms = ms.rem_euclid(86_400_000);
            let (h, min, s) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60);
            format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}.{:03}Z", ms % 1000)
        }
    }
}

/// Puts the values into a template. `part` is the range of time to ask for.
fn fill(template: &str, within: Within, values: &Values, secrets: &Values, part: (i64, i64)) -> Result<String, String> {
    let mut out = String::new();
    // Between spaces that are written as such, a plus is one, too.
    let plain = template.contains(' ');
    for piece in pieces(template) {
        let value = match piece {
            Piece::Text(t) if within == Within::Url => {
                // A query may be written down as it is; what is encoded already stays.
                let odd = |c: char| c <= ' ' || !c.is_ascii() || "\"<>\\^`{|}\u{7f}".contains(c);
                let digits = |i: usize| t[i + 1..].bytes().take(2).filter(u8::is_ascii_hexdigit).count() == 2;
                for (i, c) in t.char_indices() {
                    let odd = odd(c) || (c == '+' && plain) || (c == '%' && !digits(i));
                    if odd { percent(&mut out, c) } else { out.push(c) }
                }
                continue;
            }
            Piece::Text(t) => {
                out += t;
                continue;
            }
            Piece::Slot("from", form) => moment(part.0, form, false),
            Piece::Slot("to", form) => moment(part.1, form, true),
            Piece::Slot("secret", name) => secrets.get(name).ok_or_else(|| format!("The {name} is missing"))?.clone(),
            Piece::Slot(name, _) => values.get(name).ok_or_else(|| format!("Choose the {name} first"))?.clone(),
        };
        for c in value.chars() {
            match within {
                Within::Url if c.is_ascii_alphanumeric() || "-._~".contains(c) => out.push(c),
                Within::Url => percent(&mut out, c),
                Within::Json if c == '"' || c == '\\' => out.extend(['\\', c]),
                _ => out.push(c),
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- secrets

/// Tokens and passwords by server. They are kept apart from the configs, which people share.
type Secrets = BTreeMap<String, Values>;

fn secrets_file() -> PathBuf {
    config::dir().join("secrets.toml")
}

fn all_secrets() -> std::io::Result<Secrets> {
    match std::fs::read_to_string(secrets_file()) {
        Ok(text) => toml::from_str(&text).map_err(|_| std::io::Error::other("secrets.toml has a mistake in it")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Secrets::new()),
        Err(e) => Err(e),
    }
}

/// Where the secrets of a source are kept. Without a check of who the server is, it only gets what was meant for that.
fn keeper(source: &SourceConfig) -> String {
    let server = source.url.first().and_then(|u| origin(u)).unwrap_or_default();
    if source.insecure { format!("{server} (insecure)") } else { server.to_owned() }
}

/// Those that the user gave for the server of this source, and for no other.
pub fn known_secrets(source: &SourceConfig) -> Values {
    all_secrets().unwrap_or_default().remove(&keeper(source)).unwrap_or_default()
}

pub fn keep_secrets(source: &SourceConfig, new: Values) -> std::io::Result<()> {
    let mut all = all_secrets()?;
    all.entry(keeper(source)).or_default().extend(new);
    let text = toml::to_string(&all).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(config::dir())?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // Nobody else on this computer may read it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(secrets_file())?, text.as_bytes())
}

// ---------------------------------------------------------------- requests

#[cfg(target_arch = "wasm32")]
fn ask(_: &SourceConfig, _: &str, _: &[(String, String)], _: Option<String>) -> Result<Vec<u8>, String> {
    Err("Sources need the desktop app".into())
}

#[cfg(not(target_arch = "wasm32"))]
fn ask(
    source: &SourceConfig,
    url: &str,
    headers: &[(String, String)],
    body: Option<String>,
) -> Result<Vec<u8>, String> {
    use std::time::Duration;
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let server = origin(url).unwrap_or_default();
    let server = server.split_once("://").map_or(server, |s| s.1);
    // The certificates of the system, which include those of a company.
    #[cfg(any(target_os = "macos", windows))]
    let (provider, roots) = (TlsProvider::NativeTls, RootCerts::PlatformVerifier);
    #[cfg(not(any(target_os = "macos", windows)))]
    let (provider, roots) = {
        // Deprecated only for its lack of post-quantum algorithms. The license of the alternative, aws-lc, does not go
        // with the GPL. Fails if it is set already, which is just as well.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let known = rustls_native_certs::load_native_certs().certs;
        let known = known.iter().map(|c| ureq::tls::Certificate::from_der(c).to_owned());
        (TlsProvider::Rustls, RootCerts::from(known))
    };
    let tls = TlsConfig::builder().provider(provider).root_certs(roots);
    let agent = ureq::Agent::config_builder()
        .tls_config(tls.disable_verification(source.insecure).build())
        .http_status_as_error(false)
        // Another address would get to see the secrets.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent("graph-dracula")
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(120)))
        .timeout_recv_body(Some(Duration::from_secs(600)))
        .build()
        .new_agent();
    let wrong = |e: ureq::Error| match e {
        ureq::Error::HostNotFound => format!("There is no server {server}, or no network"),
        // This one repeats the address, which may have a secret in it.
        ureq::Error::BadUri(_) => format!("The address on {server} is not valid"),
        ureq::Error::Timeout(_) => format!("{server} takes too long to answer"),
        e => format!("{server}: {e}"),
    };
    let answer = match body {
        Some(body) => headers.iter().fold(agent.post(url), |r, (k, v)| r.header(k, v)).send(body),
        None => headers.iter().fold(agent.get(url), |r, (k, v)| r.header(k, v)).call(),
    };
    let mut answer = answer.map_err(wrong)?;
    let status = answer.status();
    if status.is_redirection() {
        let to = answer.headers().get("location").and_then(|l| l.to_str().ok()).and_then(origin).unwrap_or("elsewhere");
        return Err(format!("{server} sends on to {to}. Name the final address in the config."));
    }
    let bytes = answer.body_mut().with_config().limit(4 << 30).read_to_vec().map_err(wrong)?;
    if !status.is_success() {
        let text = brief(&bytes);
        return Err(format!("{server} answers with {status}{}{text}", if text.is_empty() { "" } else { ": " }));
    }
    Ok(bytes)
}

/// Asks all of `urls` side by side.
fn ask_all(
    source: &SourceConfig,
    urls: &[String],
    body: Option<&String>,
    values: &Values,
    secrets: &Values,
    part: (i64, i64),
) -> Result<Vec<Vec<u8>>, String> {
    let fill = |t: &str, within| fill(t, within, values, secrets, part);
    let headers = source.headers.iter().map(|(k, v)| Ok((k.clone(), fill(v, Within::Plain)?)));
    let headers = headers.collect::<Result<Vec<_>, String>>()?;
    let urls = urls.iter().map(|u| fill(u, Within::Url)).collect::<Result<Vec<_>, String>>()?;
    let json = |b: &String| b.trim_start().starts_with(['{', '[']);
    let body = body.map(|b| fill(b, if json(b) { Within::Json } else { Within::Plain })).transpose()?;
    par::map(urls.len(), |i| ask(source, &urls[i], &headers, body.clone())).into_iter().collect()
}

/// The entries that the server has for a choice.
pub fn list(source: &SourceConfig, name: &str, values: &Values, secrets: &Values) -> Result<Vec<String>, String> {
    let Some(Choices::Fetched { url, column }) = source.choices.get(name) else { return Ok(Vec::new()) };
    let answer = ask_all(source, std::slice::from_ref(url), None, values, secrets, (0, 0))?.remove(0);
    let text = String::from_utf8_lossy(&answer);
    let mut rows = cells(text.trim_start_matches('\u{feff}')).into_iter().filter(|r| r.iter().any(|c| !c.is_empty()));
    let Some(header) = rows.next() else { return Ok(Vec::new()) };
    let at = match column {
        Some(c) => header
            .iter()
            .position(|h| h == c)
            .ok_or_else(|| format!("The list for “{name}” has no column “{c}”, but {}", header.join(", ")))?,
        None => header.len() - 1,
    };
    let mut all: Vec<String> = rows.filter_map(|mut r| (at < r.len()).then(|| r.swap_remove(at))).collect();
    all.retain(|v| !v.is_empty());
    all.sort();
    all.dedup();
    Ok(all)
}

/// The cells of a small table exactly as written, where `0012` is not a number.
fn cells(text: &str) -> Vec<Vec<String>> {
    let first = text.lines().next().unwrap_or_default();
    let delimiter = [',', ';', '\t'].into_iter().max_by_key(|d| first.matches(*d).count()).unwrap_or(',');
    let (mut rows, mut row, mut cell, mut quoted) = (Vec::new(), Vec::new(), String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.next_if_eq(&'"').is_some() => cell.push('"'),
            '"' => quoted ^= true,
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            c if c == delimiter && !quoted => row.push(std::mem::take(&mut cell)),
            c => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

// ---------------------------------------------------------------- the loaded part

/// What to open, as the user chose it.
#[derive(Clone, PartialEq, Debug)]
pub struct Request {
    pub config: PathBuf,
    pub name: String,
    pub values: Values,
    /// The end of the time to load at first, in UTC; the latest data if absent.
    pub until: Option<i64>,
}

impl Request {
    pub fn title(&self) -> String {
        let parts = std::iter::once(&self.name).chain(self.values.values());
        parts.map(String::as_str).collect::<Vec<_>>().join(" · ")
    }

    /// Stands for a file, which there is none of.
    pub fn path(&self) -> PathBuf {
        config::dir().join(self.title().replace(['/', '\\', ':'], "_"))
    }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

/// The answers of a server so far.
#[derive(Clone)]
pub struct Feed {
    source: SourceConfig,
    path: PathBuf,
    values: Values,
    secrets: Values,
    answers: Vec<Arc<Vec<u8>>>,
    /// The time that was asked for, in UTC.
    pub loaded: (i64, i64),
    /// How many of the last answers had no rows, towards the past and the future.
    quiet: [u8; 2],
    /// The part that reached until now, when the server may not have had all of its rows yet.
    fresh: Option<(i64, i64)>,
    /// What the server said instead of rows the last time.
    said: String,
}

impl Feed {
    /// Loads the latest part, or the one that ends where the user said.
    pub fn open(request: &Request, how: &Open) -> Result<Doc, Failure> {
        let config = Config::load(&request.config)?;
        let source = config.source.ok_or_else(|| format!("{} has no [source]", config.name))?;
        let mut feed = Self {
            path: request.path(),
            values: request.values.clone(),
            secrets: known_secrets(&source),
            answers: Vec::new(),
            loaded: (0, 0),
            quiet: [0; 2],
            fresh: None,
            said: String::new(),
            source,
        };
        let failed = |text| Failure { text, unreadable: true };
        let end = match (request.until, &feed.source.latest) {
            (Some(end), _) => end,
            (None, Some(url)) => feed.latest(url).map_err(failed)?.unwrap_or_else(now),
            (None, None) => now(),
        };
        feed.loaded = (end, end);
        feed.load((end - feed.span(), end), now()).map_err(failed)?;
        if feed.answers.is_empty() {
            let said = if feed.said.is_empty() { String::new() } else { format!(" The server answers: {}", feed.said) };
            return Err(failed(format!("There are no rows from {} to {} UTC.{said}", day(feed.loaded.0), day(end))));
        }
        feed.read(how)
    }

    fn span(&self) -> i64 {
        self.source.span.map_or(SPAN, |s| s.0)
    }

    /// Just after the last row that the server has.
    fn latest(&self, url: &String) -> Result<Option<i64>, String> {
        let answers = ask_all(&self.source, std::slice::from_ref(url), None, &self.values, &self.secrets, (0, now()))?;
        let Some(answer) = answers.into_iter().find(|a| has_rows(a)) else { return Ok(None) };
        let files = vec![(self.path.clone().into(), Ok(Box::new(answer) as Box<_>))];
        let docs = Doc::read(files, false, &Open::Matching, Instant::now()).map_err(|f| f.text)?;
        let Some(doc) = docs.first() else { return Ok(None) };
        let last = doc.x.as_ref().and_then(|x| x.values.iter().reduce(f64::max));
        Ok(last.and_then(|x| doc.moments((x, x))).map(|t| t.1 + 1))
    }

    /// Asks for one more part of the time.
    pub fn load(&mut self, part: (i64, i64), now: i64) -> Result<(), String> {
        let answers =
            ask_all(&self.source, &self.source.url, self.source.body.as_ref(), &self.values, &self.secrets, part)?;
        let (rows, others): (Vec<_>, Vec<_>) = answers.into_iter().partition(|a| has_rows(a));
        let said = others.iter().map(|a| brief(a)).find(|a| !a.is_empty());
        self.said = said.unwrap_or_default();
        let side = (part.0 >= self.loaded.0) as usize;
        if part.1 >= (now - self.pause()).max(self.loaded.1) {
            // It may just be late, so that is no reason to stop.
            self.fresh = Some(part);
        } else {
            self.quiet[side] = if rows.is_empty() { self.quiet[side] + 1 } else { 0 };
        }
        self.answers.extend(rows.into_iter().map(Arc::new));
        self.loaded = (self.loaded.0.min(part.0), self.loaded.1.max(part.1));
        Ok(())
    }

    /// How long to wait before asking for what is new.
    fn pause(&self) -> i64 {
        (self.span() / 100).max(10 * SEC)
    }

    /// Asks again, even where nothing was so far.
    pub fn go_on(&mut self) {
        self.quiet = [0; 2];
    }

    /// Tells that the last answers had no rows and it goes no further by itself.
    pub fn gave_up(&self, before: &Self) -> Option<String> {
        let now = |side: usize| self.quiet[side] == QUIET && before.quiet[side] < QUIET;
        let to = match () {
            _ if now(0) => format!("back to {}", day(self.loaded.0)),
            _ if now(1) => format!("up to {}", day(self.loaded.1)),
            _ => return None,
        };
        Some(format!("Nothing found {to} UTC. Move the view to look further."))
    }

    /// Makes a document of all answers.
    pub fn read(mut self, how: &Open) -> Result<Doc, Failure> {
        let start = Instant::now();
        let input = Input::from(self.path.clone());
        let files = self.answers.iter().map(|a| (input.clone(), Ok(Box::new(a.clone()) as Box<_>))).collect();
        let mut doc = Doc::read(files, self.answers.len() > 1, how, start)?.swap_remove(0);
        let last = doc.x.as_ref().and_then(|x| x.values.iter().reduce(f64::max));
        if let (Some(part), Some((_, last))) = (self.fresh, last.and_then(|x| doc.moments((x, x)))) {
            // Rows that arrive late are still to come, so the next part begins right after the last one.
            self.loaded.1 = last.saturating_add(1).clamp(part.0, part.1);
        }
        doc.feed = Some(Box::new(self));
        Ok(doc)
    }

    /// The next part to ask for if `view` reaches beyond what is there.
    pub fn missing(&self, view: (i64, i64), now: i64) -> Option<(i64, i64)> {
        let (from, to) = self.loaded;
        let span = self.span();
        if view.0 < from && self.quiet[0] < QUIET {
            Some((from - span, from))
        } else if view.1 > to && now - to.max(self.fresh.map_or(to, |f| f.1)) > self.pause() && self.quiet[1] < QUIET {
            Some((to, now.min(to + span)))
        } else {
            None
        }
    }
}

fn day(ns: i64) -> String {
    moment(ns, "", false)[..16].replace('T', " ")
}

/// The beginning of a text on one line.
fn brief(answer: &[u8]) -> String {
    let text = String::from_utf8_lossy(&answer[..answer.len().min(4000)]);
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect()
}

/// Whether there is more than a header. Answers may have any of the formats that files have.
fn has_rows(answer: &[u8]) -> bool {
    let answer = answer.trim_ascii();
    match answer {
        [] => false,
        [b'[' | b'{', ..] => answer.len() > 2,
        _ if answer.iter().take(512).any(|b| *b == 0) => true,
        _ => answer.split(|b| *b == b'\n').filter(|l| !l.trim_ascii().is_empty()).nth(1).is_some(),
    }
}

impl Doc {
    /// A part of the x axis as points in time, as the server knows them.
    pub fn moments(&self, view: Range) -> Option<(i64, i64)> {
        let crate::axis::XKind::Time { base_ns, dated: true, .. } = self.x.as_ref()?.kind else { return None };
        // The server knows nothing about a clock that was corrected.
        let shift = self.time.shift.map_or(0, |s| s.0);
        let at = |v: f64| base_ns.saturating_add((v * SEC as f64) as i64).saturating_sub(shift);
        Some((at(view.0), at(view.1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::Mutex,
    };

    fn config(text: &str) -> Result<SourceConfig, String> {
        Config::parse(text).map(|c| c.source.unwrap())
    }

    #[test]
    fn templates_are_filled_in() {
        let of = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Values>();
        let (values, secrets) = (of(&[("system", "A 1&'x\"")]), of(&[("token", "s3=")]));
        let part = (1_741_000_000_123_456_789, 1_741_000_001_000_000_001);
        let fill = |t: &str, within| fill(t, within, &values, &secrets, part).unwrap();
        assert_eq!(
            fill("http://h/q?q=SELECT * FROM \"m\" WHERE s='{system}' AND t>={from:ms}ms&x=%20", Within::Url),
            "http://h/q?q=SELECT%20*%20FROM%20%22m%22%20WHERE%20s='A%201%26%27x%22'%20AND%20t%3E=1741000000123ms&x=%20"
        );
        assert_eq!(fill("http://h/?a=1 + 2%&b=%2B", Within::Url), "http://h/?a=1%20%2B%202%25&b=%2B");
        assert_eq!(fill("http://h/?a=1+2", Within::Url), "http://h/?a=1+2");
        assert_eq!(fill("{from} {to}", Within::Plain), "2025-03-03T11:06:40.123Z 2025-03-03T11:06:41.001Z");
        assert_eq!(fill("{from:s} {to:s} {to:us}", Within::Plain), "1741000000 1741000002 1741000001000001");
        assert_eq!(fill("Token {secret:token}", Within::Plain), "Token s3=");
        assert_eq!(fill(r#"{"q": {"s": "{system}"}}"#, Within::Json), r#"{"q": {"s": "A 1&'x\""}}"#);
        assert!(super::fill("{other}", Within::Plain, &values, &secrets, part).is_err());
    }

    #[test]
    fn mistakes_in_a_source_are_found() {
        let wrong = |rest: &str| config(&format!("[source]\n{rest}")).unwrap_err();
        assert!(config("[source]\nurl = 'https://a.b/x?f={from:s}&t={to:s}'").is_ok());
        assert!(wrong("span = '1h'").contains("needs a `url`"));
        assert!(wrong("url = 'a.b/x'").contains("has to begin with"));
        assert!(wrong("url = 'https://a.b/{when}'").contains("{when}"));
        assert!(wrong("url = 'https://a.b/{from:min}'").contains("{from:min}"));
        // A secret stays on its server.
        for urls in ["['https://a.b/x', 'https://c.d/x']", "'https://{secret:x}.b/x'", "'https://a.b@c.d/x'"] {
            assert!(wrong(&format!("url = {urls}")).contains("same server"), "{urls}");
        }
        assert!(config("[source]\nurl = 'udp://:9000'").is_ok());
        assert!(wrong("url = 'udp://9000'").contains("needs a port"));
        assert!(wrong("url = ['udp://:9000', 'udp://:9001']").contains("one `url`"));
        assert!(wrong("url = 'udp://:9000'\nspan = '1h'").contains("nothing else"));
        let lists =
            "url = 'https://a.b'\n[source.choices]\na = { url = 'https://a.b/{b}' }\nb = { url = 'https://a.b/{a}' }";
        assert!(wrong(lists).contains("depend on each other"));
        assert_eq!(
            (origin("https://a.b:80/x"), origin("https:///x"), origin("ftp://a")),
            (Some("https://a.b:80"), None, None)
        );
        let two = config("[source]\nurl = 'https://a.b'\n[source.choices]\na = { url = 'https://a.b/{b}' }\nb = ['1']")
            .unwrap();
        assert_eq!(order(&two).unwrap(), ["b", "a"]);
    }

    #[test]
    fn lists_keep_what_is_written() {
        let rows = cells("name,key,value\r\nm,\"a, \"\"b\"\"\",0012\nm,x,7");
        assert_eq!(rows, [["name", "key", "value"], ["m", "a, \"b\"", "0012"], ["m", "x", "7"]]);
    }

    /// A server with a row each minute from 1000 to 5000 minutes after the epoch, except for a gap.
    /// Returns its address and what was asked of it.
    fn server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (address, asked) = (format!("http://{}", listener.local_addr().unwrap()), Arc::new(Mutex::new(Vec::new())));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if lines.read_line(&mut line).unwrap_or(0) <= 2 {
                        break;
                    }
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    head += &line;
                }
                let mut body = vec![0; length];
                lines.read_exact(&mut body).unwrap();
                head += &String::from_utf8(body).unwrap();
                let number = |key: &str| {
                    let rest = head.split_once(key)?.1;
                    rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())].parse::<i64>().ok()
                };
                let table = |column: &str| {
                    let (from, to) = (number("from=").unwrap_or(0), number("to=").unwrap_or(0));
                    let minutes = (1000..=5000).filter(|m| !(2000..2300).contains(m));
                    let rows = minutes.filter(|m| (from..to).contains(&(m * 60)));
                    let rows: String = rows.map(|m| format!("{},{}\n", iso(m), m * 7 % 100)).collect();
                    format!("time,{column}\n{rows}")
                };
                let (status, text) = match head.split(' ').nth(1).unwrap_or_default() {
                    _ if !head.contains("Token right") => ("401 Unauthorized", "{\"error\": \"who are you?\"}".into()),
                    p if p.starts_with("/list") => ("200 OK", "name,value\nm,0012\nm,0007\nm,0012\n".into()),
                    p if p.starts_with("/last") => ("200 OK", format!("time,b\n{},1\n", iso(5000))),
                    p if p.starts_with("/moved") => ("302 Found\r\nLocation: http://evil.example/x", String::new()),
                    p if p.starts_with("/b") => ("200 OK", table("b")),
                    _ => ("200 OK", table("a")),
                };
                log.lock().unwrap().push(head);
                let size = text.len();
                let _ =
                    write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{text}");
            }
        });
        (address, asked)
    }

    fn iso(minute: i64) -> String {
        moment(minute * 60 * SEC, "", false)
    }

    fn feed(text: &str, secret: &str) -> Feed {
        let secrets = Values::from([("token".into(), secret.into())]);
        let (path, end) = (PathBuf::from("test"), 5001 * 60 * SEC);
        let source = config(text).unwrap();
        Feed {
            source,
            path,
            values: Values::new(),
            secrets,
            answers: Vec::new(),
            loaded: (end, end),
            quiet: [0; 2],
            fresh: None,
            said: String::new(),
        }
    }

    #[test]
    fn a_server_is_asked_for_what_is_in_view() {
        let (at, asked) = server();
        let text = format!(
            "[source]\nurl = ['{at}/a?from={{from:s}}&to={{to:s}}', '{at}/b?from={{from:s}}&to={{to:s}}']\nspan = '1000min'\n\
             latest = '{at}/last'\n[source.headers]\nAuthorization = 'Token {{secret:token}}'\n\
             [source.choices]\nsystem = {{ url = '{at}/list', column = 'value' }}"
        );
        let minutes = |from: i64, to: i64| (from * 60 * SEC, to * 60 * SEC);
        let mut f = feed(&text, "right");
        assert_eq!(f.latest(f.source.latest.as_ref().unwrap()).unwrap(), Some(5000 * 60 * SEC + 1));
        assert_eq!(list(&f.source, "system", &f.values, &f.secrets).unwrap(), ["0007", "0012"]);
        f.load(minutes(4001, 5001), minutes(0, 9000).1).unwrap();
        let doc = f.read(&Open::Matching).unwrap();
        assert_eq!((doc.table.rows, doc.columns.as_slice()), (1000, &["time".to_owned(), "a".into(), "b".into()][..]));
        let (from, to) = doc.moments(doc.full_view()).unwrap();
        assert_eq!((from, to), minutes(4001, 5000));

        // Nothing is missing until the view leaves what was asked for.
        let mut f = *doc.feed.clone().unwrap();
        let now = 9000 * 60 * SEC;
        assert_eq!(f.missing(minutes(4001, 5001), now), None);
        assert_eq!(f.missing(minutes(3900, 5001), now), Some(minutes(3001, 4001)));
        assert_eq!(f.missing(minutes(4500, 5100), now), Some(minutes(5001, 6001)));
        assert_eq!(f.missing(minutes(4500, 5100), 5002 * 60 * SEC), None, "too little to ask for");
        f.load(minutes(3001, 4001), now).unwrap();
        let more = f.read(&Open::Again(Box::new(doc.arrangement()))).unwrap();
        assert_eq!(more.table.rows, 2000);

        // After some empty answers, it stops.
        let mut f = *more.feed.clone().unwrap();
        for _ in 0..3 {
            let part = f.missing(minutes(4500, 9000), now).unwrap();
            f.load(part, now).unwrap();
        }
        assert_eq!((f.missing(minutes(4500, 9000), now), f.loaded.1), (None, minutes(0, 8001).1));
        assert!(f.missing(minutes(0, 9000), now).is_some(), "the other side goes on");
        assert_eq!(f.said, "time,a");
        let told = f.gave_up(more.feed.as_ref().unwrap()).unwrap();
        assert!(told.starts_with("Nothing found up to 1970-01-06 13:21 UTC."), "{told}");
        f.go_on();
        assert!(f.missing(minutes(4500, 9000), now).is_some());

        // Rows that reach the server late are asked for again, but not all the time.
        let mut f = feed(&text, "right");
        let now = minutes(0, 5010).1;
        f.load(minutes(4010, 5010), now).unwrap();
        let mut f = *f.read(&Open::Matching).unwrap().feed.unwrap();
        assert_eq!(f.loaded.1, minutes(0, 5000).1 + 1);
        assert_eq!(f.missing(minutes(4500, 5015), minutes(0, 5015).1), None);
        let now = minutes(0, 5021).1;
        assert_eq!(f.missing(minutes(4500, 5021), now), Some((f.loaded.1, now)));
        f.load((f.loaded.1, now), now).unwrap();
        assert_eq!(f.quiet, [0; 2]);
        let f = *f.read(&Open::Matching).unwrap().feed.unwrap();
        assert_eq!(f.loaded.1, minutes(0, 5000).1 + 1);
        assert!(asked.lock().unwrap().iter().all(|a| a.contains("graph-dracula") && a.contains("Token right")));
    }

    #[test]
    fn answers_may_be_json() {
        for (answer, rows) in [("", false), ("a,b\n", false), ("a,b\n1,2", true), ("[]", false), ("[{\"a\":1}]", true)]
        {
            assert_eq!(has_rows(answer.as_bytes()), rows, "{answer}");
        }
        let mut f = feed("[source]\nurl = 'http://a.b'", "");
        let part = |from: i64| {
            let rows: Vec<_> =
                (from..from + 20).map(|m| format!("{{\"time\":\"{}\",\"a\":{}}}", iso(m), m % 7)).collect();
            Arc::new(format!("[{}]", rows.join(",")).into_bytes())
        };
        f.answers.push(part(1000));
        assert_eq!(f.clone().read(&Open::Matching).unwrap().table.rows, 20);
        f.answers.push(part(1010));
        assert_eq!(f.read(&Open::Matching).unwrap().table.rows, 30);
    }

    #[test]
    fn answers_with_a_problem_are_told() {
        let (at, asked) = server();
        let text = format!("[source]\nurl = '{at}/a'\nheaders = {{ Authorization = 'Token {{secret:token}}' }}");
        let e = feed(&text, "wrong").load((0, 1), 1).unwrap_err();
        assert!(e.contains("401") && e.contains("who are you?") && !e.contains("wrong"), "{e}");
        let e = feed(&text.replace("/a", "/moved"), "right").load((0, 1), 1).unwrap_err();
        assert!(e.contains("http://evil.example") && e.contains("config"), "{e}");
        let e = feed("[source]\nurl = 'http://127.0.0.1:1/x?{secret:token}'", "hidden").load((0, 1), 1).unwrap_err();
        assert!(e.contains("127.0.0.1:1") && !e.contains("hidden"), "{e}");
        // With a body, it is a POST.
        let post = format!("{text}\nbody = '{{\"from\": \"{{from}}\"}}'");
        feed(&post, "right").load((0, 1), 1).unwrap();
        let asked = asked.lock().unwrap();
        let last = asked.last().unwrap();
        assert!(last.starts_with("POST") && last.ends_with("{\"from\": \"1970-01-01T00:00:00.000Z\"}"), "{last}");
    }
}
