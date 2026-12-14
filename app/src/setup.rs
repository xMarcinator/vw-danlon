//! The app's data directory: `config.toml` (the CLI's format), `app.toml`
//! (theme and where secrets are kept), the state and trip files, and what
//! is missing for the screens to show anything.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use vw_danlon::backup::{self, Backup};
use vw_danlon::config::{CalendarUse, Config};
use vw_danlon::connected_cars::{self, Vehicle};
use vw_danlon::db;
use vw_danlon::service::{self, AccountAccess, SyncOutcome};
use vw_danlon::state::State;
use vw_danlon::trip_store;

use crate::secrets::{self, Secret, SecretStore};

/// A config for a first run: what `Config` requires and nothing else.
const STARTER_CONFIG: &str = "# Written by the vw-danlon app; the CLI reads this file too.\n\
employee_number = \"\"\n\n[danlon]\n";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Light,
    Dark,
    #[default]
    System,
}

impl Theme {
    pub const ALL: [Theme; 3] = [Theme::Light, Theme::Dark, Theme::System];

    pub fn id(self) -> &'static str {
        match self {
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::System => "system",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Theme::Light => "Light",
            Theme::Dark => "Dark",
            Theme::System => "System",
        }
    }
}

/// How hours show: "7,50" (decimal, as Danløn has them) or "7:30".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HoursFormat {
    #[default]
    Decimal,
    Minutes,
}

impl HoursFormat {
    pub const ALL: [HoursFormat; 2] = [HoursFormat::Decimal, HoursFormat::Minutes];

    pub fn label(self) -> &'static str {
        match self {
            HoursFormat::Decimal => "Decimal",
            HoursFormat::Minutes => "Hours and minutes",
        }
    }

    /// Seven and a half hours in this format.
    pub fn example(self) -> &'static str {
        match self {
            HoursFormat::Decimal => "7,50",
            HoursFormat::Minutes => "7:30",
        }
    }

    fn is_decimal(&self) -> bool {
        *self == HoursFormat::Decimal
    }
}

/// `app.toml`: the app's own settings, beside the CLI's config.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppSettings {
    pub theme: Theme,
    /// Keep secrets in this file (relative to the directory, readable only
    /// by you) instead of the platform's secret store. Off unless set.
    pub secret_file: Option<String>,
    /// The wide layout's sidebar shows as a rail of icons.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sidebar_collapsed: bool,
    /// How worked hours, norm and differences show.
    #[serde(skip_serializing_if = "HoursFormat::is_decimal")]
    pub hours: HoursFormat,
}

/// The file name used when the user opts in to keeping secrets in a file.
pub const SECRET_FILE: &str = "secrets.json";

/// Something that keeps the screens from showing data; the app opens on
/// Settings naming it.
#[derive(Debug, Clone, PartialEq)]
pub enum Problem {
    NoDir(String),
    BadAppSettings(String),
    NoConfig(PathBuf),
    BadConfig(String),
    SecretStore(String),
    NoCalendar,
    NoTrips,
    BadTrips(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::NoDir(e) => write!(f, "No data folder: {e}"),
            Problem::BadAppSettings(e) => write!(f, "App settings can't be read: {e}"),
            Problem::NoConfig(p) => write!(
                f,
                "No config file at {}. Save the settings below to create it.",
                p.display()
            ),
            Problem::BadConfig(e) => write!(f, "The config file can't be used: {e}"),
            Problem::SecretStore(e) => write!(
                f,
                "Secrets can't be read: {e}. Turn on \u{201c}Keep secrets in a file\u{201d} below to use a file only you can read."
            ),
            Problem::NoCalendar => write!(f, "No work calendar yet: add it under Calendars below."),
            Problem::NoTrips => write!(
                f,
                "No trips yet: import the Min Volkswagen export or sync the account."
            ),
            Problem::BadTrips(e) => write!(f, "The stored data can't be read: {e}"),
        }
    }
}

/// The imported trips, for the Trips source section.
#[derive(Debug, Clone, PartialEq)]
pub struct TripsSummary {
    pub count: usize,
    pub first: Option<chrono::NaiveDate>,
    pub last: Option<chrono::NaiveDate>,
}

/// The account sync, as far as it can be told without calling it.
#[derive(Debug, Clone, PartialEq)]
pub enum AccountStatus {
    NotSetUp,
    Connected {
        email: String,
        last_sync: Option<String>,
    },
    NoToken {
        email: String,
    },
    Unknown(String),
}

/// Everything the app read from its data directory at start.
pub struct Setup {
    pub dir: PathBuf,
    pub settings: AppSettings,
    pub config: Option<Config>,
    /// The config file's text, for the Settings form.
    pub config_text: Option<String>,
    pub trips: Option<TripsSummary>,
    /// When the trips and state were moved in from the JSON files.
    pub migrated: Option<db::Migrated>,
    pub account: AccountStatus,
    pub problems: Vec<Problem>,
}

impl Setup {
    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }

    pub fn app_path(&self) -> PathBuf {
        self.dir.join("app.toml")
    }

    pub fn secret_store(&self) -> Box<dyn SecretStore> {
        secrets::store(self.settings.secret_file.as_ref().map(|f| self.dir.join(f)))
    }

    /// Reads the data directory; what is missing or broken becomes a
    /// [`Problem`], never an error.
    pub fn load(dir: Result<PathBuf>) -> Setup {
        let dir = match dir {
            Ok(d) => d,
            Err(e) => {
                return Setup {
                    dir: PathBuf::new(),
                    settings: AppSettings::default(),
                    config: None,
                    config_text: None,
                    trips: None,
                    migrated: None,
                    account: AccountStatus::NotSetUp,
                    problems: vec![Problem::NoDir(format!("{e:#}"))],
                };
            }
        };
        let mut problems = Vec::new();
        let settings = match read_app_settings(&dir.join("app.toml")) {
            Ok(s) => s,
            Err(e) => {
                problems.push(Problem::BadAppSettings(format!("{e:#}")));
                AppSettings::default()
            }
        };
        let mut setup = Setup {
            dir,
            settings,
            config: None,
            config_text: None,
            trips: None,
            migrated: None,
            account: AccountStatus::NotSetUp,
            problems,
        };
        let store = setup.secret_store();
        let link = match store.get(&Secret::CalendarLink) {
            Ok(l) => l,
            Err(e) => {
                setup.problems.push(Problem::SecretStore(format!("{e:#}")));
                None
            }
        };

        let path = setup.config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                match with_calendar_links(&text, link.as_deref(), Some(store.as_ref()))
                    .and_then(|t| Config::from_text(&t, &path))
                {
                    Ok(cfg) => setup.config = Some(cfg),
                    Err(e) => setup.problems.push(Problem::BadConfig(format!("{e:#}"))),
                }
                setup.config_text = Some(text);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                setup.problems.push(Problem::NoConfig(path));
            }
            Err(e) => setup.problems.push(Problem::BadConfig(format!(
                "reading {}: {e}",
                path.display()
            ))),
        }

        if let Some(cfg) = &setup.config {
            if cfg.calendar.is_none() {
                setup.problems.push(Problem::NoCalendar);
            }
            match trip_store::summary(&cfg.database, cfg.timezone) {
                Ok(t) => {
                    if t.count == 0 {
                        setup.problems.push(Problem::NoTrips);
                    }
                    setup.trips = Some(TripsSummary {
                        count: t.count,
                        first: t.first,
                        last: t.last_end,
                    });
                }
                Err(e) => setup.problems.push(Problem::BadTrips(format!("{e:#}"))),
            }
            setup.migrated = db::migrated(&cfg.database).ok().flatten();
            setup.account = account_status(cfg, store.as_ref());
        } else if link.is_none()
            && setup
                .problems
                .iter()
                .any(|p| matches!(p, Problem::NoConfig(_)))
        {
            setup.problems.push(Problem::NoCalendar);
        }
        setup
    }

    /// Saves the theme in `app.toml`.
    pub fn set_theme(&mut self, theme: Theme) -> Result<()> {
        self.settings.theme = theme;
        write_app_settings(&self.app_path(), &self.settings)
    }

    /// Saves how hours show in `app.toml`.
    pub fn set_hours_format(&mut self, hours: HoursFormat) -> Result<()> {
        self.settings.hours = hours;
        write_app_settings(&self.app_path(), &self.settings)
    }

    /// Saves whether the sidebar is collapsed in `app.toml`.
    pub fn set_sidebar_collapsed(&mut self, collapsed: bool) -> Result<()> {
        self.settings.sidebar_collapsed = collapsed;
        write_app_settings(&self.app_path(), &self.settings)
    }

    /// Turns the opt-in secrets file on or off in `app.toml`.
    pub fn set_secret_file(&mut self, on: bool) -> Result<()> {
        self.settings.secret_file = on.then(|| SECRET_FILE.to_string());
        write_app_settings(&self.app_path(), &self.settings)
    }
}

fn account_status(cfg: &Config, store: &dyn SecretStore) -> AccountStatus {
    let state = match State::load(&cfg.database) {
        Ok(s) => s,
        Err(e) => return AccountStatus::Unknown(format!("{e:#}")),
    };
    let email = state
        .account
        .as_ref()
        .map(|a| a.email.clone())
        .or_else(|| cfg.connected_cars.as_ref().and_then(|c| c.email.clone()));
    let Some(email) = email else {
        return AccountStatus::NotSetUp;
    };
    match store.get(&Secret::DeviceToken(email.clone())) {
        Ok(Some(_)) => AccountStatus::Connected {
            last_sync: state
                .account
                .and_then(|a| a.last_sync)
                .map(|t| t.format("%-d %b %Y %H:%M").to_string()),
            email,
        },
        Ok(None) => AccountStatus::NoToken { email },
        Err(e) => AccountStatus::Unknown(format!("{e:#}")),
    }
}

fn read_app_settings(path: &Path) -> Result<AppSettings> {
    match std::fs::read_to_string(path) {
        Ok(t) => toml::from_str(&t).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_app_settings(path: &Path, settings: &AppSettings) -> Result<()> {
    write_atomic(path, &toml::to_string(settings)?)
}

/// `text` with `[calendar] source` set to `link`, when there is one: the
/// app keeps the link in the secret store, not in the config file. Without
/// a link, a `[calendar]` without a source (as a backup from another
/// device has it) reads as no work calendar, so the app asks for it. Each extra
/// calendar with an `id` and no `source` gets its link from `store`; one
/// without a link stays unread.
fn with_calendar_links(
    text: &str,
    link: Option<&str>,
    store: Option<&dyn SecretStore>,
) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    if let (Some(store), Some(extra)) = (
        store,
        doc.get_mut("extra_calendars")
            .and_then(|c| c.as_array_of_tables_mut()),
    ) {
        for cal in extra.iter_mut() {
            let Some(id) = cal.get("id").and_then(|i| i.as_str()) else {
                continue;
            };
            if cal.contains_key("source") {
                continue;
            }
            if let Ok(Some(link)) = store.get(&Secret::ExtraCalendarLink(id.to_string())) {
                cal["source"] = toml_edit::value(link);
            }
        }
    }
    let Some(link) = link else {
        return Ok(doc.to_string());
    };
    let cal = doc
        .entry("calendar")
        .or_insert(toml_edit::table())
        .as_table_mut()
        .context("calendar must be a table")?;
    cal["source"] = toml_edit::value(link);
    Ok(doc.to_string())
}

/// `words` trimmed, without empty words and case-insensitive duplicates
/// (the first one is kept).
pub fn clean_words(words: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in words {
        let w = w.trim();
        if !w.is_empty() && !out.iter().any(|o| o.to_lowercase() == w.to_lowercase()) {
            out.push(w.to_string());
        }
    }
    out
}

/// `words` without the one at `index` (the pill's ×).
pub fn remove_word(words: &[String], index: usize) -> Vec<String> {
    let mut out = words.to_vec();
    if index < out.len() {
        out.remove(index);
    }
    out
}

/// `words` followed by the words typed in a word field: a comma separates
/// words, e.g. "Hjemmearbejde, Hjemme".
pub fn add_words(words: &[String], typed: &str) -> Vec<String> {
    clean_words(
        words
            .iter()
            .cloned()
            .chain(typed.split(',').map(String::from)),
    )
}

/// What the Settings screen saves.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingsForm {
    pub workplace: String,
    pub home: String,
    /// `[home_working]`; none leaves it as it is.
    pub home_working: Option<HomeWorkingForm>,
    /// The private words (`calendar.private_keywords`); none leaves them
    /// as they are.
    pub private_words: Option<Vec<String>>,
}

/// The Settings screen's Working from home section.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeWorkingForm {
    pub keywords: Vec<String>,
    pub at_home_address: bool,
}

impl HomeWorkingForm {
    fn from_config(cfg: Option<&Config>) -> HomeWorkingForm {
        let h = cfg.map(|c| c.home_working.clone()).unwrap_or_default();
        HomeWorkingForm {
            keywords: h.keywords,
            at_home_address: h.at_home_address,
        }
    }

    fn keywords(&self) -> Vec<String> {
        clean_words(self.keywords.iter().cloned())
    }
}

impl SettingsForm {
    /// The form as the config has it now.
    pub fn from_config(cfg: Option<&Config>) -> SettingsForm {
        SettingsForm {
            workplace: cfg.and_then(|c| c.workplace.clone()).unwrap_or_default(),
            home: cfg
                .and_then(|c| c.mileage.as_ref())
                .and_then(|m| m.home.clone())
                .unwrap_or_default(),
            home_working: Some(HomeWorkingForm::from_config(cfg)),
            private_words: Some(cfg.map(|c| c.private_words().to_vec()).unwrap_or_default()),
        }
    }
}

/// Saves `workplace` as the fixed workplace in `config.toml` (the detected
/// one, from Settings or Mileage), the rest of the config as it is.
pub fn save_workplace(setup: &Setup, workplace: &str) -> Result<()> {
    let form = SettingsForm {
        workplace: workplace.to_string(),
        ..SettingsForm::from_config(setup.config.as_ref())
    };
    save(setup, &form)
}

/// The workplace detected from the kept calendar for the current month,
/// when none is configured (see [`service::effective_workplace`]): `None`
/// when one is configured or the calendar can't be read, `Some(None)` when
/// there is no clear candidate. Reads the database: call it off the UI
/// thread.
pub fn detected_workplace(cfg: &Config) -> Option<Option<String>> {
    if cfg.workplace.is_some() {
        return None;
    }
    let today = chrono::Utc::now().with_timezone(&cfg.timezone).date_naive();
    let month = vw_danlon::month::Month {
        year: chrono::Datelike::year(&today),
        month: chrono::Datelike::month(&today),
    };
    let cal = service::calendar(cfg, month, service::CalendarMode::Cached).ok()?;
    Some(service::effective_workplace(cfg, &cal.occurrences, month).map(|(w, _)| w))
}

/// Saves the form to `config.toml` (created when missing, comments kept).
/// Nothing is written unless the resulting config can be read.
pub fn save(setup: &Setup, form: &SettingsForm) -> Result<()> {
    let path = setup.config_path();
    let old = setup.config_text.as_deref().unwrap_or(STARTER_CONFIG);
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;

    let workplace = form.workplace.trim();
    if workplace.is_empty() {
        doc.remove("workplace");
    } else {
        doc["workplace"] = toml_edit::value(workplace);
    }
    let home = form.home.trim();
    match doc.get_mut("mileage").and_then(|m| m.as_table_like_mut()) {
        Some(m) if home.is_empty() => {
            m.remove("home");
        }
        Some(m) => {
            m.insert("home", toml_edit::value(home));
        }
        None if !home.is_empty() => {
            bail!("home is part of the mileage logbook: set it up on the Mileage screen first")
        }
        None => {}
    }
    if let Some(h) = &form.home_working {
        // The defaults need no section; an existing one is kept up to date.
        let default = vw_danlon::config::HomeWorkingConfig::default();
        let words = h.keywords();
        if doc.contains_key("home_working")
            || words != default.keywords
            || h.at_home_address != default.at_home_address
        {
            if !doc.contains_key("home_working") {
                let mut t = toml_edit::Table::new();
                t.decor_mut()
                    .set_prefix("\n# Working from home, set in the app.\n");
                doc.insert("home_working", toml_edit::Item::Table(t));
            }
            let t = doc["home_working"]
                .as_table_like_mut()
                .context("[home_working] is not a table")?;
            t.insert(
                "keywords",
                toml_edit::value(words.iter().collect::<toml_edit::Array>()),
            );
            t.insert("at_home_address", toml_edit::value(h.at_home_address));
        }
    }
    // The private words belong to the work calendar: without one they are
    // not in effect and are left as they are.
    let current = setup
        .config
        .as_ref()
        .and_then(|c| c.calendar.as_ref())
        .map(|c| &c.private_keywords);
    if let (Some(typed), Some(current)) = (&form.private_words, current) {
        // Written when they change, or kept up to date when the file has
        // them.
        let new_words = clean_words(typed.iter().cloned());
        let in_file = doc
            .get("calendar")
            .and_then(|c| c.as_table_like())
            .is_some_and(|c| c.contains_key("private_keywords"));
        if in_file || *current != new_words {
            let cal = doc
                .entry("calendar")
                .or_insert(toml_edit::table())
                .as_table_like_mut()
                .context("[calendar] is not a table")?;
            cal.insert(
                "private_keywords",
                toml_edit::value(new_words.iter().collect::<toml_edit::Array>()),
            );
        }
    }
    write_checked(setup, &doc.to_string())
}

/// Writes `new` as `config.toml` (created when missing) when it differs,
/// once it reads as a config with the links from the secret store.
fn write_checked(setup: &Setup, new: &str) -> Result<()> {
    let path = setup.config_path();
    let store = setup.secret_store();
    let link = store.get(&Secret::CalendarLink)?;
    Config::from_text(
        &with_calendar_links(new, link.as_deref(), Some(store.as_ref()))?,
        &path,
    )
    .context("not saved")?;
    if setup.config_text.as_deref() != Some(new) {
        std::fs::create_dir_all(&setup.dir)
            .with_context(|| format!("creating {}", setup.dir.display()))?;
        write_atomic(&path, new)?;
    }
    Ok(())
}

/// What a calendar added in Settings is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewCalendar {
    /// The work calendar: it replaces the one there is.
    WorkingHours,
    /// An extra calendar for private appointments.
    Extra(CalendarUse),
}

impl NewCalendar {
    pub const ALL: [NewCalendar; 3] = [
        NewCalendar::WorkingHours,
        NewCalendar::Extra(CalendarUse::Private),
        NewCalendar::Extra(CalendarUse::WordsOnly),
    ];

    pub fn label(self) -> &'static str {
        use_label(match self {
            NewCalendar::WorkingHours => None,
            NewCalendar::Extra(u) => Some(u),
        })
    }
}

/// A calendar's use, as Settings names it (none: the work calendar).
pub fn use_label(usage: Option<CalendarUse>) -> &'static str {
    match usage {
        None => "Working hours",
        Some(CalendarUse::Private) => "Private",
        Some(CalendarUse::WordsOnly) => "Words only",
    }
}

/// Adds the calendar at `source` (a share link or a .ics file): it is read
/// once to check it and to learn its name (a link's copy is kept), then its
/// link goes to the secret store. Working hours replaces the work
/// calendar's link; an extra calendar is listed in `config.toml` with its
/// use and name. The text says what was added.
pub fn add_calendar(setup: &Setup, source: &str, kind: NewCalendar) -> Result<String> {
    let source = source.trim();
    if source.is_empty() {
        bail!("paste the calendar's share link or the path of a .ics file");
    }
    let path = setup.config_path();
    let old = setup.config_text.as_deref().unwrap_or(STARTER_CONFIG);
    let cfg = match &setup.config {
        Some(c) => c.clone(),
        None => Config::from_text(&with_calendar_links(old, None, None)?, &path)
            .context("the config can't be used yet")?,
    };
    std::fs::create_dir_all(&setup.dir)
        .with_context(|| format!("creating {}", setup.dir.display()))?;
    let found = service::check_calendar(&cfg, source)?;
    let store = setup.secret_store();
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let (secret, name) = match kind {
        NewCalendar::WorkingHours => {
            if let (Some(expected), Some(found)) =
                (cfg.calendar.as_ref().and_then(|c| c.name.as_ref()), &found)
                && !found.trim().eq_ignore_ascii_case(expected.trim())
            {
                bail!(
                    "the calendar is {found:?}, but config.toml expects {expected:?} (calendar.name)"
                );
            }
            (Secret::CalendarLink, found.unwrap_or_else(|| "Work".into()))
        }
        NewCalendar::Extra(usage) => {
            let name = found.unwrap_or_else(|| file_stem(source));
            let id = format!("c{}", chrono::Utc::now().timestamp_millis());
            let mut t = toml_edit::Table::new();
            t["id"] = toml_edit::value(&id);
            t["use"] = toml_edit::value(usage.id());
            t["name"] = toml_edit::value(&name);
            let list = doc
                .entry("extra_calendars")
                .or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
                .as_array_of_tables_mut()
                .context("extra_calendars is not a list of tables")?;
            if list.is_empty() {
                t.decor_mut().set_prefix(
                    "\n# Calendars for private appointments, added in the app (links in the secret store).\n",
                );
            }
            list.push(t);
            (Secret::ExtraCalendarLink(id), name)
        }
    };
    let new = doc.to_string();
    let link = match &secret {
        Secret::CalendarLink => Some(source.to_string()),
        _ => store.get(&Secret::CalendarLink)?,
    };
    // The new config must read with the new link before anything is kept.
    let mut check: toml_edit::DocumentMut =
        with_calendar_links(&new, link.as_deref(), Some(store.as_ref()))?.parse()?;
    if let Secret::ExtraCalendarLink(_) = &secret
        && let Some(added) = check
            .get_mut("extra_calendars")
            .and_then(|c| c.as_array_of_tables_mut())
            .and_then(|l| l.iter_mut().last())
    {
        added["source"] = toml_edit::value(source);
    }
    Config::from_text(&check.to_string(), &path).context("not added")?;
    store
        .set(&secret, source)
        .context("the calendar link can't be kept")?;
    if setup.config_text.as_deref() != Some(new.as_str())
        && let Err(e) = write_atomic(&path, &new)
    {
        if matches!(secret, Secret::ExtraCalendarLink(_)) {
            let _ = store.delete(&secret);
        }
        return Err(e);
    }
    Ok(format!("Added {name} ({})", kind.label()))
}

/// A .ics file's name without the extension, else "Calendar".
fn file_stem(source: &str) -> String {
    Path::new(source.split(['?', '#']).next().unwrap_or(source))
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !source.contains("://") && !s.is_empty())
        .unwrap_or("Calendar")
        .to_string()
}

/// Removes the extra calendar at `index` of `[[extra_calendars]]` from
/// `config.toml` and its link from the secret store. The work calendar is
/// not removable.
pub fn remove_calendar(setup: &Setup, index: usize) -> Result<()> {
    let path = setup.config_path();
    let old = setup
        .config_text
        .as_deref()
        .context("the config can't be used yet")?;
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let list = doc
        .get_mut("extra_calendars")
        .and_then(|c| c.as_array_of_tables_mut())
        .filter(|l| index < l.len())
        .context("no such calendar")?;
    let id = list
        .get(index)
        .and_then(|t| t.get("id"))
        .and_then(|i| i.as_str())
        .map(String::from);
    list.remove(index);
    if list.is_empty() {
        doc.remove("extra_calendars");
    }
    write_checked(setup, &doc.to_string())?;
    if let Some(id) = id {
        setup
            .secret_store()
            .delete(&Secret::ExtraCalendarLink(id))
            .context("the calendar is removed, but its link can't be deleted")?;
    }
    Ok(())
}

/// What the Mileage screen's setup asks for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MileageForm {
    pub driver_name: String,
    pub registration_number: String,
    pub home: String,
}

/// Rates written by the mileage setup, as in the example config: kr/km up
/// to the threshold, kr/km above it, threshold km. The user checks them on
/// skat.dk.
const DEFAULT_RATES: [(i32, f64, f64, i64); 1] = [(2026, 3.94, 2.28, 20_000)];

/// Adds a `[mileage]` section with the default rates to `config.toml`
/// (created when missing, comments kept). Nothing is written unless the
/// resulting config can be read.
pub fn add_mileage(setup: &Setup, form: &MileageForm) -> Result<()> {
    let path = setup.config_path();
    let driver = form.driver_name.trim();
    let plate = form.registration_number.trim();
    if driver.is_empty() || plate.is_empty() {
        bail!("the logbook needs your name and the car's registration number");
    }
    let old = setup.config_text.as_deref().unwrap_or(STARTER_CONFIG);
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    if doc.contains_key("mileage") {
        bail!("{} already has a [mileage] section", path.display());
    }
    let mut mileage = toml_edit::Table::new();
    mileage.decor_mut().set_prefix(
        "\n# Tax-free mileage allowance (skattefri kørselsgodtgørelse), set up in the app.\n",
    );
    mileage["driver_name"] = toml_edit::value(driver);
    mileage["registration_number"] = toml_edit::value(plate);
    let home = form.home.trim();
    if !home.is_empty() {
        mileage["home"] = toml_edit::value(home);
    }
    let mut rates = toml_edit::ArrayOfTables::new();
    for (i, (year, low, high, threshold)) in DEFAULT_RATES.into_iter().enumerate() {
        let mut r = toml_edit::Table::new();
        if i == 0 {
            r.decor_mut()
                .set_prefix("\n# Rates from Skatterådet. VERIFY on skat.dk before use.\n");
        }
        r["year"] = toml_edit::value(i64::from(year));
        r["low"] = toml_edit::value(low);
        r["high"] = toml_edit::value(high);
        r["threshold_km"] = toml_edit::value(threshold);
        rates.push(r);
    }
    mileage.insert("rates", toml_edit::Item::ArrayOfTables(rates));
    // The logbook's km go on lønart 39 (Kilometerpenge), as in the example
    // config, unless the config names another.
    if let Some(danlon) = doc.get_mut("danlon").and_then(|d| d.as_table_like_mut())
        && !danlon.contains_key("mileage_lonart")
    {
        danlon.insert("mileage_lonart", toml_edit::value("39"));
    }
    doc.insert("mileage", toml_edit::Item::Table(mileage));
    let new = doc.to_string();
    Config::from_text(&new, &path).context("not saved")?;
    std::fs::create_dir_all(&setup.dir)
        .with_context(|| format!("creating {}", setup.dir.display()))?;
    write_atomic(&path, &new)
}

/// The account's email, or an error saying to connect it.
fn account_email(cfg: &Config) -> Result<(State, String)> {
    let state = State::load(&cfg.database)?;
    let email = AccountAccess::new(cfg, &state)
        .email
        .context("no Min Volkswagen account is connected")?;
    Ok((state, email))
}

/// Registers this device with the account and keeps the device token in
/// `store`; the password is used once and never stored.
pub fn connect_account(
    cfg: &Config,
    store: &dyn SecretStore,
    email: &str,
    password: &str,
) -> Result<()> {
    let email = email.trim();
    if email.is_empty() || password.is_empty() {
        bail!("enter the account's email and password");
    }
    let secret = Secret::DeviceToken(email.to_string());
    // Nothing is registered that cannot be kept.
    store.get(&secret)?;
    let state = State::load(&cfg.database)?;
    let access = AccountAccess::new(cfg, &state);
    let token = connected_cars::register_device(access.namespace, email, password)?;
    store
        .set(&secret, &token)
        .context("the device token can't be kept")?;
    service::remember_account(cfg, email)
}

/// The state file and the connected account's device token from `store`.
fn account_token(cfg: &Config, store: &dyn SecretStore) -> Result<(State, String)> {
    let (state, email) = account_email(cfg)?;
    let token = store
        .get(&Secret::DeviceToken(email.clone()))?
        .with_context(|| format!("no device token for {email}: connect the account again"))?;
    Ok((state, token))
}

/// Fetches the trips from a few days before the newest stored one from
/// the account.
pub fn sync_account(
    cfg: &Config,
    store: &dyn SecretStore,
    today: NaiveDate,
) -> Result<SyncOutcome> {
    sync_account_days(cfg, store, None, today)
}

/// Fetches the trips on `days` (first, last) from the account, else since
/// the newest stored one: a trip the car reported late is found again.
pub fn sync_account_days(
    cfg: &Config,
    store: &dyn SecretStore,
    days: Option<(NaiveDate, NaiveDate)>,
    today: NaiveDate,
) -> Result<SyncOutcome> {
    let (state, token) = account_token(cfg, store)?;
    let (from, to) = days.unzip();
    service::sync_trips_with(
        cfg,
        &AccountAccess::new(cfg, &state),
        &token,
        from,
        to,
        today,
    )
}

/// The cars on the connected account, to pick one in Settings; not kept.
pub fn account_vehicles(cfg: &Config, store: &dyn SecretStore) -> Result<Vec<Vehicle>> {
    let (state, token) = account_token(cfg, store)?;
    service::account_vehicles(&AccountAccess::new(cfg, &state), &token)
}

/// Saves the car picked in Settings as `connected_cars.vehicle` (its plate,
/// else its id), the car trips are synced from. With the logbook set up,
/// its plate is the logbook's registration number too.
pub fn save_vehicle(setup: &Setup, vehicle: &Vehicle) -> Result<()> {
    let path = setup.config_path();
    let old = setup
        .config_text
        .as_deref()
        .context("the config can't be used yet")?;
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let plate = vehicle.plate.trim();
    if !doc.contains_key("connected_cars") {
        let mut t = toml_edit::Table::new();
        t.decor_mut()
            .set_prefix("\n# The Min Volkswagen account's car, picked in the app.\n");
        doc.insert("connected_cars", toml_edit::Item::Table(t));
    }
    doc["connected_cars"]
        .as_table_like_mut()
        .context("[connected_cars] is not a table")?
        .insert(
            "vehicle",
            toml_edit::value(if plate.is_empty() { &vehicle.id } else { plate }),
        );
    if let Some(m) = doc.get_mut("mileage").and_then(|m| m.as_table_like_mut())
        && !plate.is_empty()
    {
        m.insert("registration_number", toml_edit::value(plate));
    }
    write_checked(setup, &doc.to_string())
}

/// Deletes the device token and forgets the account.
pub fn disconnect_account(cfg: &Config, store: &dyn SecretStore) -> Result<()> {
    let (_, email) = account_email(cfg)?;
    store.delete(&Secret::DeviceToken(email))?;
    service::forget_account(cfg)
}

/// Moves the data of the folder `from` the CLI used into the app's folder
/// (see [`backup::import_folder`]: the folder's trips.json and state.json
/// are deleted once the data is stored). A device token the CLI kept in a
/// `token_file` is copied too and kept in the app's secret store. The text
/// says what was done.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub fn import_old_data(setup: &Setup, from: &Path) -> Result<String> {
    let done = backup::import_folder(from, &setup.dir)?;
    let mut text = format!("Imported {} trips", done.trips);
    if done.zero_km > 0 {
        text.push_str(&format!(", {} skipped (0 km)", done.zero_km));
    }
    if !done.deleted.is_empty() {
        let names: Vec<String> = done
            .deleted
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        text.push_str(&format!(
            "; deleted {} from {}",
            names.join(" and "),
            from.display()
        ));
    }
    if let Some(note) = copy_token(setup, from)? {
        text.push_str(&format!("; {note}"));
    }
    Ok(text)
}

/// Copies the CLI's `token_file` (relative to its folder) and keeps its
/// device token in the app's secret store; what was done, if anything.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn copy_token(setup: &Setup, from: &Path) -> Result<Option<String>> {
    let path = setup.config_path();
    let text = std::fs::read_to_string(&path)?;
    let Ok(cfg) = Config::from_text(&with_calendar_links(&text, None, None)?, &path) else {
        return Ok(None);
    };
    let Some(file) = cfg
        .connected_cars
        .as_ref()
        .and_then(|c| c.token_file.as_deref())
    else {
        return Ok(None);
    };
    let name = Path::new(file)
        .file_name()
        .context("token_file has no file name")?;
    let source = from.join(name);
    if !source.exists() {
        return Ok(None);
    }
    std::fs::copy(&source, file).with_context(|| format!("copying {}", source.display()))?;
    let state = State::load(&cfg.database)?;
    let access = AccountAccess::new(&cfg, &state);
    let (Some(email), Some(token)) = (access.email.clone(), access.token().ok()) else {
        return Ok(None);
    };
    let store = setup.secret_store();
    store
        .set(&Secret::DeviceToken(email.clone()), &token)
        .context("the device token can't be kept")?;
    Ok(Some(format!(
        "the device token for {email} is kept in {}",
        store.describe()
    )))
}

/// The backup of the app's data, as a file name and its text.
pub fn export_backup(setup: &Setup) -> Result<(String, String)> {
    let cfg = setup
        .config
        .as_ref()
        .context("the config can't be used yet")?;
    let backup = Backup::export(&setup.config_path(), &cfg.database)?;
    let name = format!(
        "vw-danlon-backup-{}.json",
        crate::screens::now(cfg).format("%Y-%m-%d")
    );
    Ok((name, backup.to_json()?))
}

/// Replaces the app's config, trips and state with the backup in `bytes`
/// (a file named `name`).
pub fn import_backup(setup: &Setup, name: &str, bytes: &[u8]) -> Result<String> {
    let backup = Backup::parse(name, bytes)?;
    backup.restore(&setup.dir)?;
    Ok(format!(
        "Imported the backup of {}: {} trips. Add the calendars and connect the account again.",
        backup.created.format("%-d %b %Y"),
        backup.trips.trips.len()
    ))
}

/// Writes `text` through a temp file and a rename.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// The data directory: `VW_DANLON_DIR` when set, else the platform's
/// config directory (the app's own files on Android).
pub fn data_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("VW_DANLON_DIR") {
        return Ok(d.into());
    }
    platform_dir()
}

#[cfg(not(target_os = "android"))]
fn platform_dir() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("no config directory on this system")?
        .join("vw-danlon"))
}

#[cfg(target_os = "android")]
fn platform_dir() -> Result<PathBuf> {
    use jni::objects::{JObject, JString};
    let ctx = ndk_context::android_context();
    // SAFETY: the pointers come from ndk-context, which the Android
    // launcher initialises with the process's VM and the app context.
    let vm = unsafe { jni::JavaVM::from_raw(ctx.vm().cast()) }?;
    let mut env = vm.attach_current_thread()?;
    let context = unsafe { JObject::from_raw(ctx.context().cast()) };
    let dir = env
        .call_method(&context, "getFilesDir", "()Ljava/io/File;", &[])?
        .l()?;
    let path = env
        .call_method(&dir, "getAbsolutePath", "()Ljava/lang/String;", &[])?
        .l()?;
    let path: String = env.get_string(&JString::from(path))?.into();
    Ok(PathBuf::from(path))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::secrets::FileStore;

    /// A fresh scratch directory for one test.
    pub fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vwd-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A scratch directory using the opt-in secrets file, so tests never
    /// touch the keychain.
    fn file_dir(name: &str) -> PathBuf {
        let dir = scratch(name);
        std::fs::write(dir.join("app.toml"), "secret_file = \"secrets.json\"\n").unwrap();
        dir
    }

    const MILEAGE: &str = "employee_number = \"1\"\n# keep me\n[danlon]\nmileage_lonart = \"39\"\n\n[mileage]\ndriver_name = \"A\"\nregistration_number = \"AB1\"\n[[mileage.rates]]\nyear = 2026\nlow = 3.94\nhigh = 2.28\nthreshold_km = 20000\n";

    #[test]
    fn missing_config_names_the_file() {
        let dir = file_dir("noconfig");
        let s = Setup::load(Ok(dir.clone()));
        assert_eq!(
            s.problems,
            [
                Problem::NoConfig(dir.join("config.toml")),
                Problem::NoCalendar
            ]
        );
        assert!(s.problems[0].to_string().contains("config.toml"));
    }

    #[test]
    fn bad_config_and_no_calendar_and_no_trips_are_named() {
        let dir = file_dir("bad");
        std::fs::write(dir.join("config.toml"), "employee_number = 1\n").unwrap();
        let s = Setup::load(Ok(dir.clone()));
        assert!(
            matches!(&s.problems[..], [Problem::BadConfig(e)] if e.contains("employee_number")),
            "{:?}",
            s.problems
        );

        std::fs::write(dir.join("config.toml"), MILEAGE).unwrap();
        let s = Setup::load(Ok(dir));
        assert_eq!(s.problems, [Problem::NoCalendar, Problem::NoTrips]);
    }

    /// A calendar file named `name` in `dir` with one timed event today.
    fn ics(dir: &Path, file: &str, name: &str) -> String {
        let today = chrono::Local::now().format("%Y%m%d");
        let path = dir.join(file);
        std::fs::write(
            &path,
            format!(
                "BEGIN:VCALENDAR\nX-WR-CALNAME:{name}\nBEGIN:VEVENT\nUID:1\nSUMMARY:Gym\n\
                 DTSTART;TZID=Europe/Copenhagen:{today}T100000\nDTEND;TZID=Europe/Copenhagen:{today}T110000\n\
                 END:VEVENT\nEND:VCALENDAR\n"
            ),
        )
        .unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn calendars_are_added_with_links_in_the_store_and_removed() {
        let dir = file_dir("calendars");
        std::fs::write(dir.join("config.toml"), MILEAGE).unwrap();
        let (work, personal) = (ics(&dir, "w.ics", "Work"), ics(&dir, "p.ics", "Personal"));
        let s = Setup::load(Ok(dir.clone()));
        assert_eq!(
            add_calendar(&s, &format!(" {work} "), NewCalendar::WorkingHours).unwrap(),
            "Added Work (Working hours)"
        );
        let s = Setup::load(Ok(dir.clone()));
        assert_eq!(s.problems, [Problem::NoTrips]);
        assert_eq!(
            s.config.as_ref().unwrap().calendar.as_ref().unwrap().source,
            work
        );
        add_calendar(&s, &personal, NewCalendar::Extra(CalendarUse::Private)).unwrap();

        // The links stay out of the file; the store completes the config.
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(
            text.contains("# keep me") && !text.contains(".ics"),
            "{text}"
        );
        let s = Setup::load(Ok(dir.clone()));
        let extra = &s.config.as_ref().unwrap().extra_calendars;
        assert_eq!(
            (
                extra.len(),
                extra[0].usage,
                extra[0].name.as_deref(),
                extra[0].source.as_deref()
            ),
            (
                1,
                CalendarUse::Private,
                Some("Personal"),
                Some(personal.as_str())
            )
        );
        let store = FileStore(dir.join("secrets.json"));
        let id = Secret::ExtraCalendarLink(extra[0].id.clone().unwrap());
        assert_eq!(store.get(&id).unwrap().as_deref(), Some(personal.as_str()));

        // Not a calendar, or nothing pasted: nothing is added.
        let err = add_calendar(
            &s,
            &dir.join("config.toml").to_string_lossy(),
            NewCalendar::Extra(CalendarUse::WordsOnly),
        )
        .unwrap_err();
        assert!(err.to_string().contains("is not a calendar"), "{err}");
        assert!(add_calendar(&s, "  ", NewCalendar::WorkingHours).is_err());
        assert_eq!(
            Setup::load(Ok(dir.clone()))
                .config
                .unwrap()
                .extra_calendars
                .len(),
            1
        );

        remove_calendar(&s, 0).unwrap();
        let s = Setup::load(Ok(dir.clone()));
        assert!(s.config.as_ref().unwrap().extra_calendars.is_empty());
        assert_eq!(store.get(&id).unwrap(), None);
        assert!(remove_calendar(&s, 0).is_err());
    }

    #[test]
    fn private_words_are_saved_where_they_apply() {
        let dir = file_dir("private-words");
        std::fs::write(dir.join("config.toml"), MILEAGE).unwrap();
        let work = ics(&dir, "w.ics", "Work");
        add_calendar(
            &Setup::load(Ok(dir.clone())),
            &work,
            NewCalendar::WorkingHours,
        )
        .unwrap();
        // The defaults add nothing.
        let s = Setup::load(Ok(dir.clone()));
        save(&s, &SettingsForm::from_config(s.config.as_ref())).unwrap();
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!text.contains("private_keywords"), "{text}");

        let form = SettingsForm {
            private_words: Some(add_words(&[], "Læge, Frisør ,, ")),
            ..SettingsForm::from_config(s.config.as_ref())
        };
        save(&s, &form).unwrap();
        let s = Setup::load(Ok(dir.clone()));
        let cfg = s.config.as_ref().unwrap();
        assert_eq!(cfg.private_words(), ["Læge", "Frisør"]);
        assert_eq!(
            SettingsForm::from_config(Some(cfg)).private_words,
            Some(vec!["Læge".to_string(), "Frisør".to_string()])
        );
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!text.contains(".ics"), "{text}");
        // The link is in the secret store: the CLI reads the file as one
        // without a work calendar.
        let cli = Config::load(&dir.join("config.toml")).unwrap();
        assert!(cli.calendar.is_none());
    }

    #[test]
    fn a_picked_car_is_synced_and_on_the_logbook() {
        let cars = [
            Vehicle {
                id: "123".into(),
                plate: "AB 12 345".into(),
            },
            Vehicle {
                id: "456".into(),
                plate: "CD 67 890".into(),
            },
        ];
        let dir = file_dir("vehicle");
        std::fs::write(dir.join("config.toml"), MILEAGE).unwrap();
        save_vehicle(&Setup::load(Ok(dir.clone())), &cars[1]).unwrap();
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        let wanted = cfg.connected_cars.as_ref().unwrap().vehicle.as_deref();
        assert_eq!(wanted, Some("CD 67 890"));
        assert_eq!(
            cfg.mileage.as_ref().unwrap().registration_number,
            "CD 67 890"
        );
        assert_eq!(
            connected_cars::pick_vehicle(&cars, wanted).unwrap().id,
            "456"
        );
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert!(!text.contains("AB 12 345"), "{text}");

        // Picking again replaces it; without a logbook only the car is kept.
        let dir = file_dir("vehicle-no-logbook");
        std::fs::write(
            dir.join("config.toml"),
            "employee_number = \"1\"\n[danlon]\n",
        )
        .unwrap();
        save_vehicle(&Setup::load(Ok(dir.clone())), &cars[1]).unwrap();
        save_vehicle(&Setup::load(Ok(dir.clone())), &cars[0]).unwrap();
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(
            cfg.connected_cars.unwrap().vehicle.as_deref(),
            Some("AB 12 345")
        );
        assert!(cfg.mileage.is_none());
    }

    #[test]
    fn typed_words_are_added_once_and_removed() {
        let w = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = w(&["Læge", "Frisør"]);
        for (typed, want) in [
            ("Tandlæge", w(&["Læge", "Frisør", "Tandlæge"])),
            (
                " Tandlæge , Gym,",
                w(&["Læge", "Frisør", "Tandlæge", "Gym"]),
            ),
            ("læge", w(&["Læge", "Frisør"])),
            ("Gym, GYM", w(&["Læge", "Frisør", "Gym"])),
            ("  ", w(&["Læge", "Frisør"])),
            (",,", w(&["Læge", "Frisør"])),
        ] {
            assert_eq!(add_words(&list, typed), want, "{typed:?}");
        }
        assert_eq!(remove_word(&list, 0), w(&["Frisør"]));
        assert_eq!(remove_word(&list, 1), w(&["Læge"]));
        assert_eq!(remove_word(&list, 2), list);
    }

    #[test]
    fn first_save_creates_a_config_the_cli_reads() {
        let dir = file_dir("first");
        let s = Setup::load(Ok(dir.clone()));
        let form = SettingsForm {
            workplace: "Kontorvej 1".into(),
            ..SettingsForm::default()
        };
        save(&s, &form).unwrap();
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(cfg.workplace.as_deref(), Some("Kontorvej 1"));
        assert!(cfg.calendar.is_none());
    }

    #[test]
    fn a_detected_workplace_is_saved_with_the_rest_kept() {
        let dir = file_dir("save-workplace");
        let s = Setup::load(Ok(dir.clone()));
        let form = SettingsForm {
            home_working: Some(HomeWorkingForm {
                keywords: vec!["Hjemme".into()],
                at_home_address: false,
            }),
            ..SettingsForm::default()
        };
        save(&s, &form).unwrap();
        let s = Setup::load(Ok(dir.clone()));
        let cfg = s.config.as_ref().unwrap();
        assert_eq!(detected_workplace(cfg), Some(None));
        save_workplace(&s, "Lysbrohøjen 3, 8600 Silkeborg").unwrap();
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(
            cfg.workplace.as_deref(),
            Some("Lysbrohøjen 3, 8600 Silkeborg")
        );
        assert_eq!(cfg.home_working.keywords, ["Hjemme"]);
        assert_eq!(detected_workplace(&cfg), None);
    }

    #[test]
    fn home_working_words_are_saved_and_defaults_add_nothing() {
        let dir = file_dir("home-working");
        let s = Setup::load(Ok(dir.clone()));
        save(&s, &SettingsForm::from_config(None)).unwrap();
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!text.contains("home_working"), "{text}");

        let s = Setup::load(Ok(dir.clone()));
        let form = SettingsForm {
            home_working: Some(HomeWorkingForm {
                keywords: vec![" Hjemme ".into(), "WFH".into(), "".into(), "wfh".into()],
                at_home_address: false,
            }),
            ..SettingsForm::from_config(s.config.as_ref())
        };
        save(&s, &form).unwrap();
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(cfg.home_working.keywords, ["Hjemme", "WFH"]);
        assert!(!cfg.home_working.at_home_address);
        assert_eq!(
            SettingsForm::from_config(Some(&cfg)).home_working.unwrap(),
            HomeWorkingForm {
                keywords: vec!["Hjemme".into(), "WFH".into()],
                at_home_address: false,
            }
        );
    }

    #[test]
    fn invalid_result_writes_nothing() {
        let dir = file_dir("invalid");
        std::fs::write(
            dir.join("config.toml"),
            "employee_number = \"1\"\n[danlon]\n",
        )
        .unwrap();
        let s = Setup::load(Ok(dir.clone()));
        let form = SettingsForm {
            home: "Hjemvej 3".into(),
            ..SettingsForm::default()
        };
        let err = save(&s, &form).unwrap_err();
        assert!(err.to_string().contains("Mileage screen"), "{err}");
    }

    #[test]
    fn store_failure_is_named_and_nothing_falls_back() {
        // A secrets "file" that is a directory: the store fails to read.
        let dir = scratch("broken");
        std::fs::create_dir(dir.join("vault")).unwrap();
        std::fs::write(dir.join("app.toml"), "secret_file = \"vault\"\n").unwrap();
        std::fs::write(dir.join("config.toml"), MILEAGE).unwrap();
        let s = Setup::load(Ok(dir.clone()));
        let msg = s.problems[0].to_string();
        assert!(
            matches!(s.problems[0], Problem::SecretStore(_)) && msg.contains("vault"),
            "{msg}"
        );
        assert!(save(&s, &SettingsForm::default()).is_err());
        // Only the database, created when the app first reads the data.
        let files = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name() != db::FILE_NAME)
            .count();
        assert_eq!(files, 3, "no file written");
    }

    #[test]
    fn old_data_and_a_backup_move_in() {
        let app = file_dir("import-app");
        let cli = scratch("import-cli");
        let config = "employee_number = \"1\"\n[calendar]\nsource = \"https://cal.example/SECRET.ics\"\n\
            [connected_cars]\nemail = \"a@example.com\"\ntoken_file = \"connected-cars-token\"\n[danlon]\n";
        std::fs::write(cli.join("config.toml"), config).unwrap();
        std::fs::write(
            cli.join("connected-cars-token"),
            r#"{"email": "a@example.com", "device_token": "dev-1"}"#,
        )
        .unwrap();
        std::fs::write(
            cli.join("trips.json"),
            r#"{"trips": [{"start": "2026-10-05T07:32:00+02:00", "end": "2026-10-05T08:05:00+02:00",
                "start_odometer": null, "distance_km": 24.1, "from": "Hjem", "to": "Kontor",
                "start_pos": null, "end_pos": null}]}"#,
        )
        .unwrap();

        let setup = Setup::load(Ok(app.clone()));
        let text = import_old_data(&setup, &cli).unwrap();
        assert!(
            text.starts_with(&format!(
                "Imported 1 trips; deleted trips.json from {}; the device token for a@example.com is kept in",
                cli.display()
            )),
            "{text}"
        );
        let setup = Setup::load(Ok(app.clone()));
        assert_eq!(setup.trips.as_ref().unwrap().count, 1);
        assert!(matches!(setup.account, AccountStatus::Connected { .. }));
        assert!(cli.join("config.toml").exists() && !cli.join("trips.json").exists());

        // The backup has no calendar link: the phone asks for one.
        let (_, json) = export_backup(&setup).unwrap();
        assert!(!json.contains("SECRET") && !json.contains("dev-1"));
        let phone = file_dir("import-phone");
        let text =
            import_backup(&Setup::load(Ok(phone.clone())), "b.json", json.as_bytes()).unwrap();
        assert!(text.contains(": 1 trips."), "{text}");
        let phone = Setup::load(Ok(phone));
        assert!(
            phone.problems.contains(&Problem::NoCalendar),
            "{:?}",
            phone.problems
        );
        assert_eq!(phone.trips.as_ref().unwrap().count, 1);
    }

    #[test]
    fn app_settings_round_trip() {
        let dir = file_dir("appsettings");
        let mut s = Setup::load(Ok(dir.clone()));
        assert_eq!(s.settings.secret_file.as_deref(), Some(SECRET_FILE));
        s.set_theme(Theme::Dark).unwrap();
        assert!(!s.settings.sidebar_collapsed);
        s.set_sidebar_collapsed(true).unwrap();
        assert_eq!(s.settings.hours, HoursFormat::Decimal);
        s.set_hours_format(HoursFormat::Minutes).unwrap();
        let s = Setup::load(Ok(dir.clone()));
        assert_eq!(s.settings.hours, HoursFormat::Minutes);
        assert_eq!(s.settings.theme, Theme::Dark);
        assert!(s.settings.sidebar_collapsed);
        assert_eq!(s.settings.secret_file.as_deref(), Some(SECRET_FILE));

        let mut settings = s.settings.clone();
        settings.secret_file = None;
        let mut s = s;
        s.set_secret_file(false).unwrap();
        assert_eq!(read_app_settings(&dir.join("app.toml")).unwrap(), settings);

        std::fs::write(
            dir.join("app.toml"),
            "theme = \"pink\"\nsecret_file = \"secrets.json\"\n",
        )
        .unwrap();
        assert!(
            read_app_settings(&dir.join("app.toml"))
                .unwrap_err()
                .to_string()
                .contains("app.toml")
        );
    }

    #[test]
    fn mileage_setup_adds_a_section_the_cli_reads_and_unblocks_home() {
        let dir = file_dir("mileage-setup");
        std::fs::write(
            dir.join("config.toml"),
            "employee_number = \"1\"\n# keep me\n[danlon]\n",
        )
        .unwrap();
        let s = Setup::load(Ok(dir.clone()));
        let form = |driver: &str| MileageForm {
            driver_name: driver.into(),
            registration_number: " AB12345 ".into(),
            home: "Hjemvej 3".into(),
        };
        let err = add_mileage(&s, &form(" ")).unwrap_err();
        assert!(err.to_string().contains("your name"), "{err}");

        add_mileage(&s, &form("Test Testesen")).unwrap();
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(
            text.contains("# keep me") && text.contains("skat.dk"),
            "{text}"
        );
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        let m = cfg.mileage.as_ref().unwrap();
        assert_eq!(
            (m.driver_name.as_str(), m.registration_number.as_str()),
            ("Test Testesen", "AB12345")
        );
        assert_eq!(m.home.as_deref(), Some("Hjemvej 3"));
        assert_eq!(m.rate(2026).unwrap().low, 3.94);
        assert_eq!(cfg.danlon.mileage_lonart.as_deref(), Some("39"));

        let s = Setup::load(Ok(dir.clone()));
        let err = add_mileage(&s, &form("Again")).unwrap_err();
        assert!(err.to_string().contains("already has"), "{err}");
        // Home can now be changed in Settings.
        let settings = SettingsForm {
            home: "Nyvej 1".into(),
            ..SettingsForm::from_config(s.config.as_ref())
        };
        save(&s, &settings).unwrap();
        let cfg = Config::load(&dir.join("config.toml")).unwrap();
        assert_eq!(cfg.mileage.unwrap().home.as_deref(), Some("Nyvej 1"));
    }

    #[test]
    fn sync_without_an_account_or_token_says_so() {
        let dir = file_dir("sync-none");
        std::fs::write(dir.join("config.toml"), MILEAGE).unwrap();
        let s = Setup::load(Ok(dir.clone()));
        let cfg = s.config.as_ref().unwrap();
        let store = s.secret_store();
        let today = NaiveDate::from_ymd_opt(2026, 10, 25).unwrap();
        let err = sync_account(cfg, store.as_ref(), today).unwrap_err();
        assert!(
            err.to_string().contains("no Min Volkswagen account"),
            "{err}"
        );

        service::remember_account(cfg, "a@example.com").unwrap();
        let err = sync_account(cfg, store.as_ref(), today).unwrap_err();
        assert!(
            err.to_string()
                .contains("no device token for a@example.com"),
            "{err}"
        );
        let err = connect_account(cfg, store.as_ref(), "a@example.com", "").unwrap_err();
        assert!(err.to_string().contains("password"), "{err}");

        store
            .set(&Secret::DeviceToken("a@example.com".into()), "dev-1")
            .unwrap();
        assert!(matches!(
            Setup::load(Ok(dir.clone())).account,
            AccountStatus::Connected { .. }
        ));
        disconnect_account(cfg, store.as_ref()).unwrap();
        assert_eq!(Setup::load(Ok(dir)).account, AccountStatus::NotSetUp);
        assert_eq!(
            store
                .get(&Secret::DeviceToken("a@example.com".into()))
                .unwrap(),
            None
        );
    }
}
