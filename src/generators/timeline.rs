use crate::generators::banners::{CharacterBanner, PaidBanner, SupportBanner};
use crate::generators::common::{self, parse_master_utc_date};
use crate::generators::jp_events::{
    AdditionalGachaBanner, AdditionalGachaKind, CampaignTimelineMetadata,
    LegendRaceTimelineMetadata, NewsTimelineEvent, NewsTimelineKind,
};
use crate::generators::planner::GlobalNewsTimelineMetadata;
use crate::store::{self, StoreFile};
use anyhow::{Context, Result};
use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc,
};
use chrono_tz::Europe::Berlin;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::{env, fs};

/// Support card titles in brackets; 77 holds the card's character or group name.
const SUPPORT_CARD_NAME_CATEGORY: i64 = 76;
const SUPPORT_CARD_CHARACTER_NAME_CATEGORY: i64 = 77;
const GROUP_SUPPORT_CARD_TYPE: i64 = 3;

const JP_LAUNCH_YEAR: i32 = 2021;
const JP_LAUNCH_MONTH: u32 = 2;
const JP_LAUNCH_DAY: u32 = 24;
const GLOBAL_LAUNCH_YEAR: i32 = 2025;
const GLOBAL_LAUNCH_MONTH: u32 = 6;
const GLOBAL_LAUNCH_DAY: u32 = 26;
const FALLBACK_ACCELERATION_RATE: f64 = 1.6;
const MIN_ACCELERATION_RATE: f64 = 1.2;
const MAX_ACCELERATION_RATE: f64 = 2.5;
const RECENT_ANCHOR_WINDOW_DAYS: i64 = 365;
const FALLBACK_RECENT_ANCHORS: usize = 18;
const GROUPING_JP_WINDOW_DAYS: i64 = 3;
const FAMILY_ADJUSTMENT_SAMPLE_LIMIT: usize = 6;
const TIMELINE_ALGORITHM_VERSION: u8 = 48;
/// How much later in JP a banner Global confirmed must have come for Global to have skipped an
/// unconfirmed one of its kind.
const SKIPPED_BANNER_MARGIN_DAYS: i64 = 30;
/// Maximum JP release separation for an unconfirmed JP banner whose pickups were merged into a
/// Global banner to be treated as absorbed rather than a distant future rerun.
const MERGED_BANNER_JP_WINDOW_DAYS: i64 = 90;
/// Ignore sentinel far-future end dates (e.g. 2050 permanent head-start banners) when overriding
/// banner end dates from a Global master.
const MAX_GLOBAL_BANNER_DURATION_DAYS: i64 = 120;
/// An anniversary's first mission campaign starts in JP within this many days up to its JP date.
const ANNIVERSARY_CAMPAIGN_WINDOW_DAYS: i64 = 14;
const LEGEND_RACE_FALLBACK_IMAGE_URL: &str =
    "https://gametora.com/images/umamusume/events/2022/03_legend_race.png";
const LEGEND_RACE_FALLBACK_IMAGE_PATH: &str =
    "assets/timeline-images/events/legend-race/fallback.webp";

#[derive(Debug, Clone, Serialize)]
pub struct BannerTimeline {
    pub version: u8,
    pub calculation: TimelineCalculation,
    pub anniversaries: Vec<TimelineAnniversary>,
    pub events: Vec<BannerTimelineEvent>,
    /// English and Japanese names of every card an event picks up, by card id.
    pub card_names: BTreeMap<i64, crate::jp_names::CardNames>,
    /// Present when an unreleased Global CDN master overlays preliminary upcoming schedule data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preliminary: Option<PreliminaryTimelineSummary>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PreliminaryTimelineSummary {
    pub resource_version: String,
    pub detected_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdn_last_modified: Option<String>,
    pub event_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged_event_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PreliminaryEventChanges {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_release_date: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_end_date: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date_shift_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_duration_days: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added_pickup_card_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed_pickup_card_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged_events: Vec<PreliminaryMergedEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preliminary_free_pulls: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PreliminaryMergedEvent {
    pub event_id: String,
    pub gacha_id: i64,
    pub title: String,
    pub estimated_release_date: DateTime<Utc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pickup_card_ids: Vec<i64>,
}

#[allow(non_snake_case)]
fn isFalse(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineCalculation {
    pub jp_launch_date: DateTime<Utc>,
    pub global_launch_date: DateTime<Utc>,
    pub fallback_acceleration_rate: f64,
    pub observed_acceleration_rate: f64,
    pub confirmed_anchor_count: usize,
    pub character_banner_month_count_likelihoods: Vec<CountLikelihood>,
    pub character_banner_gap_likelihoods: Vec<CountLikelihood>,
    pub character_banner_weekday_likelihoods: Vec<NamedLikelihood>,
    pub character_banner_month_day_likelihoods: Vec<CountLikelihood>,
    pub event_type_calendar_likelihoods: Vec<EventTypeCalendarLikelihood>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_closed_global_month: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unconfirmed_schedule_floor: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_confirmed_jp_date: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_confirmed_global_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BannerTimelineEvent {
    pub id: String,
    #[serde(rename = "type")]
    pub event_type: BannerTimelineEventType,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_mission_event_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gacha_id: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gacha_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gacha_type: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gacha_type_name: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub jp_release_date: DateTime<Utc>,
    pub global_release_date: DateTime<Utc>,
    pub estimated_end_date: DateTime<Utc>,
    pub is_confirmed: bool,
    #[serde(skip_serializing_if = "isFalse")]
    pub is_preliminary: bool,
    pub banner_duration_days: i64,
    pub tags: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pickup_card_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_characters: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_support_cards: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_support_card_names: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gametora_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub umapyoi_url: Option<String>,
    pub prediction: PredictionInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preliminary_changes: Option<PreliminaryEventChanges>,
}

impl BannerTimelineEvent {
    #[allow(non_snake_case)]
    fn hasKnownGlobalDate(&self) -> bool {
        self.is_confirmed || self.is_preliminary
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BannerTimelineEventType {
    CharacterBanner,
    SupportCardBanner,
    PaidBanner,
    StoryEvent,
    ChampionsMeeting,
    LegendRace,
    Campaign,
    LeagueOfHeroes,
    MastersChallenge,
    TrainerSkillsTest,
    FactorResearch,
    StrongestTeam,
    RacingCarnival,
    ScenarioRelease,
}

fn timeline_event_types() -> [BannerTimelineEventType; 14] {
    [
        BannerTimelineEventType::CharacterBanner,
        BannerTimelineEventType::SupportCardBanner,
        BannerTimelineEventType::PaidBanner,
        BannerTimelineEventType::StoryEvent,
        BannerTimelineEventType::ChampionsMeeting,
        BannerTimelineEventType::LegendRace,
        BannerTimelineEventType::Campaign,
        BannerTimelineEventType::LeagueOfHeroes,
        BannerTimelineEventType::MastersChallenge,
        BannerTimelineEventType::TrainerSkillsTest,
        BannerTimelineEventType::FactorResearch,
        BannerTimelineEventType::StrongestTeam,
        BannerTimelineEventType::RacingCarnival,
        BannerTimelineEventType::ScenarioRelease,
    ]
}

#[derive(Debug, Clone, Serialize)]
pub struct PredictionInfo {
    pub kind: PredictionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceleration_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_adjustment_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calendar_likelihood: Option<CalendarLikelihood>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_jp_date: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_global_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionKind {
    Confirmed,
    Preliminary,
    Interpolated,
    Extrapolated,
    Fallback,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalendarLikelihood {
    pub month_character_banner_count: usize,
    pub month_character_banner_count_probability: f64,
    pub weekday: String,
    pub weekday_probability: f64,
    pub day_of_month: u32,
    pub day_of_month_probability: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_character_gap_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_character_gap_probability: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_character_gap_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_character_gap_probability: Option<f64>,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CountLikelihood {
    pub value: usize,
    pub samples: usize,
    pub probability: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct NamedLikelihood {
    pub value: String,
    pub samples: usize,
    pub probability: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventTypeCalendarLikelihood {
    #[serde(rename = "type")]
    pub event_type: BannerTimelineEventType,
    pub samples: usize,
    pub weekday_likelihoods: Vec<NamedLikelihood>,
    pub month_day_likelihoods: Vec<CountLikelihood>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineAnniversary {
    pub index: u32,
    pub label: String,
    pub jp_date: DateTime<Utc>,
    pub global_date: DateTime<Utc>,
    pub is_confirmed: bool,
    #[serde(skip_serializing_if = "isFalse")]
    pub is_preliminary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_adjustment_days: Option<i64>,
}

#[derive(Debug, Clone)]
struct CalibrationAnchor {
    jp: DateTime<Utc>,
    global: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct ConfirmedDateLookup {
    character: BTreeMap<i64, DateTime<Utc>>,
    support: BTreeMap<i64, DateTime<Utc>>,
    paid: BTreeMap<i64, DateTime<Utc>>,
    story: BTreeMap<String, DateTime<Utc>>,
    champions: BTreeMap<String, DateTime<Utc>>,
    legend: BTreeMap<String, DateTime<Utc>>,
    /// Uma Sanpo campaigns by their news event key.
    campaign: BTreeMap<String, DateTime<Utc>>,
    /// Campaign confirmations supplied by confirmed_global_banner_dates.csv.
    csv_campaigns: BTreeMap<String, DateTime<Utc>>,
    /// News-derived event confirmations supplied by confirmed_global_banner_dates.csv.
    news_events: BTreeMap<String, DateTime<Utc>>,
    global_news: BTreeMap<i64, GlobalNewsTimelineMetadata>,
    anniversary: BTreeMap<u32, DateTime<Utc>>,
    /// Character and support banners Global skipped, by gacha id.
    skipped_characters: BTreeSet<i64>,
    skipped_supports: BTreeSet<i64>,
    /// JP banners merged into another Global banner (e.g. JP 30155 merged into Global 30151).
    absorbed_characters: BTreeSet<i64>,
    absorbed_supports: BTreeSet<i64>,
    /// Primary Global gacha_id -> JP gacha_ids absorbed into it.
    merged_character_gachas: BTreeMap<i64, Vec<i64>>,
    merged_support_gachas: BTreeMap<i64, Vec<i64>>,
    /// Exact end dates from Global master for preliminary or merged banners.
    character_end_dates: BTreeMap<i64, DateTime<Utc>>,
    support_end_dates: BTreeMap<i64, DateTime<Utc>>,
    paid_end_dates: BTreeMap<i64, DateTime<Utc>>,
    /// Keys confirmed only by an unreleased early CDN master.
    preliminary_characters: BTreeSet<i64>,
    preliminary_supports: BTreeSet<i64>,
    preliminary_paid: BTreeSet<i64>,
    preliminary_story: BTreeSet<String>,
    preliminary_champions: BTreeSet<String>,
    preliminary_legend: BTreeSet<String>,
    preliminary_campaign: BTreeSet<String>,
    preliminary_anniversary: BTreeSet<u32>,
    end_dates: BTreeMap<(ConfirmedTimelineKind, String), DateTime<Utc>>,
    /// Custom end dates supplied by confirmed_global_banner_dates.csv for non-banner rows.
    csv_end_dates: BTreeMap<(ConfirmedCsvKind, String), DateTime<Utc>>,
    /// Rows explicitly hidden by confirmed_global_banner_dates.csv.
    hidden: BTreeSet<(ConfirmedCsvKind, String)>,
}

/// The events the Global master's schedules confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ConfirmedTimelineKind {
    Story,
    Champions,
    Legend,
    Campaign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ConfirmedCsvKind {
    Character,
    Support,
    Paid,
    Story,
    Champions,
    Legend,
    Campaign,
    UmaSanpo,
    HolidayCelebration,
    LeagueOfHeroes,
    MastersChallenge,
    TrainerSkillsTest,
    FactorResearch,
    StrongestTeam,
    RacingCarnival,
    TrainingScenario,
    Anniversary,
}

#[derive(Debug, Clone)]
struct ConfirmedCsvRow {
    kind: ConfirmedCsvKind,
    key: String,
    global_date: Option<DateTime<Utc>>,
    global_end_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct ConfirmedTimelineDate {
    kind: ConfirmedTimelineKind,
    key: String,
    global_date: DateTime<Utc>,
    global_end_date: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct TimelineCharacterBanner {
    gacha_id: i64,
    year: i32,
    image: String,
    image_path: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    pickup_card_ids: Vec<i64>,
}

#[derive(Debug, Clone)]
struct TimelineSupportBanner {
    gacha_id: i64,
    year: i32,
    image: String,
    image_path: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    pickup_card_ids: Vec<i64>,
}

#[derive(Debug, Clone)]
struct TimelinePaidBanner {
    gacha_id: i64,
    gacha_type: i64,
    card_type: String,
    year: i32,
    image: String,
    image_path: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    pickup_card_ids: Vec<i64>,
}

#[derive(Debug, Clone)]
struct TimelineStoryEvent {
    master_event_id: Option<i64>,
    event_name: String,
    image: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct TimelineChampionsMeeting {
    index: usize,
    name: String,
    // Race start; the JP schedule opens signup a few days earlier.
    start_at: DateTime<Utc>,
    // Full JP schedule length from signup through results.
    schedule_days: i64,
    track: Option<String>,
    distance: Option<String>,
    conditions: Option<String>,
    image_url: Option<String>,
    image_path: Option<String>,
}

#[derive(Debug, Clone)]
struct TimelineLegendRace {
    index: usize,
    race_name: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    course: Option<String>,
    bosses: Vec<TimelineLegendBoss>,
    image_url: Option<String>,
    image_path: Option<String>,
    source_post_id: Option<i64>,
}

#[derive(Debug, Clone)]
struct TimelineLegendBoss {
    name: String,
    image: String,
    card_id: Option<i64>,
}

#[derive(Debug, Clone)]
struct TimelineCampaign {
    campaign_id: i64,
    global_mission_event_id: Option<i64>,
    jp_mission_event_id: Option<i64>,
    jp_title: Option<String>,
    mission_fingerprint: Option<String>,
    image: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    title: Option<String>,
    description: Option<String>,
    image_url: Option<String>,
    image_path: Option<String>,
    confirmed_global_start: Option<DateTime<Utc>>,
    confirmed_global_end: Option<DateTime<Utc>>,
    source_post_id: Option<i64>,
}

#[derive(Debug, Clone)]
struct GlobalMissionCampaign {
    event_id: i64,
    title: String,
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
    mission_count: usize,
    fingerprint: String,
}

#[derive(Debug, Deserialize)]
struct RawTimelineCharacterBanner {
    gacha_id: i64,
    year: i32,
    image: String,
    start_date: String,
    end_date: String,
    pickup_card_ids: Vec<i64>,
    image_path: String,
}

#[derive(Debug, Deserialize)]
struct RawTimelineSupportBanner {
    gacha_id: i64,
    year: i32,
    image: String,
    start_date: String,
    end_date: String,
    pickup_card_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
struct RawTimelinePaidBanner {
    gacha_id: i64,
    gacha_type: i64,
    card_type: String,
    year: i32,
    image: String,
    start_date: String,
    end_date: String,
    pickup_card_ids: Vec<i64>,
}

#[derive(Debug, Deserialize)]
struct RawTimelineStoryEvent {
    event_name: String,
    image: String,
    start_date: String,
    end_date: String,
}

#[derive(Debug, Deserialize)]
struct RawTimelineChampionsMeeting {
    name: String,
    start_date: String,
    schedule_days: i64,
    track: Option<String>,
    distance: Option<String>,
    conditions: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTimelineLegendRace {
    race_name: String,
    start_date: String,
    end_date: String,
    course: Option<String>,
    bosses: Option<Vec<RawTimelineLegendBoss>>,
}

#[derive(Debug, Deserialize)]
struct RawTimelineLegendBoss {
    name: Option<String>,
    image: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTimelineCampaign {
    campaign_id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    jp_title: Option<String>,
    #[serde(default)]
    jp_mission_event_id: Option<i64>,
    #[serde(default)]
    mission_fingerprint: Option<String>,
    image: String,
    start_date: String,
    end_date: String,
}

#[derive(Debug, Deserialize)]
struct RawSupportCardName {
    id: String,
    name: String,
    #[serde(default, rename = "type")]
    card_type: Option<String>,
    #[serde(default)]
    card_name: Option<String>,
    #[serde(default)]
    support_card_name: Option<String>,
}

#[derive(Debug, Clone)]
struct DatePrediction {
    global_date: DateTime<Utc>,
    kind: PredictionKind,
    acceleration_rate: Option<f64>,
    schedule_adjustment_days: Option<i64>,
    anchor_jp_date: Option<DateTime<Utc>>,
    anchor_global_date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct FamilyAdjustmentModels {
    models: BTreeMap<BannerTimelineEventType, FamilyAdjustmentModel>,
}

#[derive(Debug, Clone)]
struct FamilyAdjustmentModel {
    samples: Vec<FamilyAdjustmentSample>,
}

#[derive(Debug, Clone)]
struct FamilyAdjustmentSample {
    jp: DateTime<Utc>,
    adjustment_days: i64,
}

#[derive(Debug, Clone)]
struct CalendarLikelihoodModel {
    month_count_likelihoods: Vec<CountLikelihood>,
    character_gap_likelihoods: Vec<CountLikelihood>,
    weekday_likelihoods: Vec<NamedLikelihood>,
    month_day_likelihoods: Vec<CountLikelihood>,
    event_type_likelihoods: Vec<EventTypeCalendarLikelihood>,
    month_count_probabilities: BTreeMap<usize, f64>,
    character_gap_probabilities: BTreeMap<usize, f64>,
    weekday_probabilities: BTreeMap<u32, f64>,
    month_day_probabilities: BTreeMap<u32, f64>,
    event_type_weekday_probabilities: BTreeMap<BannerTimelineEventType, BTreeMap<u32, f64>>,
    event_type_month_day_probabilities: BTreeMap<BannerTimelineEventType, BTreeMap<u32, f64>>,
    default_event_type_weekday_probabilities: BTreeMap<BannerTimelineEventType, f64>,
    default_event_type_month_day_probabilities: BTreeMap<BannerTimelineEventType, f64>,
    default_month_count_probability: f64,
    default_character_gap_probability: f64,
    default_weekday_probability: f64,
    default_month_day_probability: f64,
}

struct PreliminaryMasterInput<'a> {
    connection: &'a Connection,
    meta: &'a crate::master_fetch::EarlyMasterMeta,
    character_banners: Vec<CharacterBanner>,
    support_banners: Vec<SupportBanner>,
    paid_banners: Vec<PaidBanner>,
    free_pulls: BTreeMap<i64, i64>,
    names: crate::jp_names::NameBook,
}

/// `jp_master` is the JP master the server keeps beside the Global one; its ids tie the Global
/// master's schedules to the JP events the timeline lists. `early_master`, when present, overlays
/// unreleased Global CDN schedule data as preliminary entries with diffs against the live estimate.
pub fn generate(
    connection: &Connection,
    jp_connection: Option<&Connection>,
    jp_master: Option<&Connection>,
    names: &crate::jp_names::NameBook,
    master_gachas: &[crate::jp_names::JpGacha],
    character_banners: &[CharacterBanner],
    support_banners: &[SupportBanner],
    paid_banners: &[PaidBanner],
    early_master: Option<(&Connection, &crate::master_fetch::EarlyMasterMeta)>,
) -> Result<BannerTimeline> {
    let baseline = generateTimelinePass(
        connection,
        jp_connection,
        jp_master,
        names,
        master_gachas,
        character_banners,
        support_banners,
        paid_banners,
        None,
    )?;

    let Some((early_connection, early_meta)) = early_master else {
        return Ok(baseline);
    };

    let early_input = PreliminaryMasterInput {
        connection: early_connection,
        meta: early_meta,
        character_banners: crate::generators::banners::generate_character_banners(
            early_connection,
        )?,
        support_banners: crate::generators::banners::generate_support_banners(early_connection)?,
        paid_banners: crate::generators::banners::generate_paid_banners(early_connection)?,
        free_pulls: loadGachaFreePulls(early_connection)?,
        names: crate::jp_names::NameBook::load(early_connection, jp_master)?,
    };

    let mut preliminary = generateTimelinePass(
        connection,
        jp_connection,
        jp_master,
        names,
        master_gachas,
        character_banners,
        support_banners,
        paid_banners,
        Some(&early_input),
    )?;

    if !preliminary.events.iter().any(|event| event.is_preliminary)
        && !preliminary
            .anniversaries
            .iter()
            .any(|anniversary| anniversary.is_preliminary)
    {
        return Ok(baseline);
    }

    annotatePreliminaryChanges(&baseline, &mut preliminary, &early_input);
    Ok(preliminary)
}

#[allow(non_snake_case)]
fn generateTimelinePass(
    connection: &Connection,
    jp_connection: Option<&Connection>,
    jp_master: Option<&Connection>,
    names: &crate::jp_names::NameBook,
    master_gachas: &[crate::jp_names::JpGacha],
    character_banners: &[CharacterBanner],
    support_banners: &[SupportBanner],
    paid_banners: &[PaidBanner],
    early: Option<&PreliminaryMasterInput<'_>>,
) -> Result<BannerTimeline> {
    let mut timeline_character_banners = load_timeline_character_banners()?;
    let mut timeline_support_banners = load_timeline_support_banners()?;
    let mut timeline_paid_banners = load_timeline_paid_banners()?;
    let from_master = append_jp_master_banners(
        master_gachas,
        &mut timeline_character_banners,
        &mut timeline_support_banners,
        &mut timeline_paid_banners,
    );
    let timeline_story_events = load_timeline_story_events(jp_connection)?;
    let mut timeline_champions_meetings = load_timeline_champions_meetings()?;
    let mut timeline_legend_races = load_timeline_legend_races(jp_connection)?;
    let mut timeline_campaigns = load_timeline_campaigns(connection)?;
    let mut additional_gacha_banners =
        crate::generators::jp_events::additional_gacha_banner_events(&from_master, master_gachas)?;
    fillMasterPickups(
        master_gachas,
        &mut timeline_character_banners,
        &mut timeline_support_banners,
        &mut timeline_paid_banners,
        &mut additional_gacha_banners,
    );
    let mut news_timeline_events = crate::generators::jp_events::timeline_events()?;
    merge_champions_meeting_news(&mut timeline_champions_meetings, &mut news_timeline_events);
    let master_dates = match jp_master {
        Some(jp_master) => globalMasterConfirmations(
            connection,
            jp_master,
            &timeline_champions_meetings,
            &timeline_story_events,
            &timeline_legend_races,
            &news_timeline_events,
        )?,
        None => Vec::new(),
    };
    let mut confirmed_dates = build_confirmed_date_lookup(
        character_banners,
        support_banners,
        paid_banners,
        &timeline_character_banners,
        &timeline_support_banners,
        &timeline_paid_banners,
        &additional_gacha_banners,
        master_dates,
    )?;
    applyGlobalBannerOverrides(
        character_banners,
        support_banners,
        &mut timeline_character_banners,
        &mut timeline_support_banners,
        &mut confirmed_dates,
        false,
    );
    if let Some(early) = early {
        let early_master_dates = match jp_master {
            Some(jp_master) => globalMasterConfirmations(
                early.connection,
                jp_master,
                &timeline_champions_meetings,
                &timeline_story_events,
                &timeline_legend_races,
                &news_timeline_events,
            )?,
            None => Vec::new(),
        };
        applyEarlyConfirmations(
            early,
            &mut timeline_character_banners,
            &mut timeline_support_banners,
            &timeline_paid_banners,
            &additional_gacha_banners,
            early_master_dates,
            &mut confirmed_dates,
        );
    }
    let mut news_campaigns = crate::generators::jp_events::campaign_timeline_metadata()?;
    news_campaigns.retain(|campaign| include_jp_campaign(campaign, &confirmed_dates));
    let matched_campaign_posts = merge_campaign_news(&mut timeline_campaigns, &news_campaigns);
    append_unmatched_campaign_news(
        &mut news_timeline_events,
        &news_campaigns,
        &matched_campaign_posts,
    );
    // Campaign titles come from the news merged above.
    confirmed_dates.anniversary = anniversaryDates(connection, &timeline_campaigns)?;
    if let Some(early) = early {
        for (index, date) in anniversaryDates(early.connection, &timeline_campaigns)? {
            if let std::collections::btree_map::Entry::Vacant(slot) =
                confirmed_dates.anniversary.entry(index)
            {
                slot.insert(date);
                confirmed_dates.preliminary_anniversary.insert(index);
            }
        }
    }
    if let Some(csv) = confirmedBannerDatesCsvSource()? {
        applyConfirmedDatesCsv(&mut confirmed_dates, &csv, &news_timeline_events)?;
    }
    merge_legend_race_news(
        &mut timeline_legend_races,
        &crate::generators::jp_events::legend_race_timeline_metadata()?,
    );
    let jp_names = crate::jp_names::bundledNames()?;
    let active_names = early.map_or(names, |early| &early.names);
    let name_connection = early.map_or(connection, |early| early.connection);
    let character_names = active_names
        .english(crate::jp_names::NameKind::UmaName)
        .clone();
    let support_names = load_support_card_names(
        name_connection,
        &character_names,
        active_names.cardCharacters(),
    )?;
    let support_card_names = load_support_card_specific_names(name_connection, &jp_names)?;
    let anchors = build_banner_confirmed_anchors(
        &timeline_character_banners,
        &timeline_support_banners,
        &confirmed_dates,
    );
    let unique_anchors = monotonic_schedule_anchors(&anchors);
    let observed_rate = calculate_recent_acceleration_rate(&unique_anchors);
    let anniversary_anchors = build_anniversary_schedule_anchors(&unique_anchors, &confirmed_dates);
    let anniversary_rate = calculate_recent_acceleration_rate(&anniversary_anchors);
    let family_adjustments = build_family_adjustment_models(
        &timeline_story_events,
        &timeline_champions_meetings,
        &timeline_legend_races,
        &timeline_campaigns,
        &news_timeline_events,
        &confirmed_dates,
        &unique_anchors,
        observed_rate,
    );
    let latest_anchor = unique_anchors
        .iter()
        .max_by_key(|anchor| anchor.global)
        .cloned();
    let latest_closed_global_month = latest_closed_global_month(&confirmed_dates);
    let unconfirmed_schedule_floor = latest_closed_global_month
        .map(|(year, month)| first_release_after_global_month(year, month));

    let mut events = Vec::new();
    events.extend(
        timeline_character_banners
            .iter()
            .filter(|banner| {
                !confirmed_dates.isHiddenBanner(ConfirmedCsvKind::Character, banner.gacha_id)
                    && !confirmed_dates
                        .skipped_characters
                        .contains(&banner.gacha_id)
                    && !confirmed_dates
                        .absorbed_characters
                        .contains(&banner.gacha_id)
            })
            .map(|banner| {
                character_event(
                    banner,
                    &character_names,
                    &confirmed_dates,
                    &unique_anchors,
                    observed_rate,
                )
            }),
    );
    events.extend(
        timeline_support_banners
            .iter()
            .filter(|banner| {
                !confirmed_dates.isHiddenBanner(ConfirmedCsvKind::Support, banner.gacha_id)
                    && !confirmed_dates.skipped_supports.contains(&banner.gacha_id)
                    && !confirmed_dates.absorbed_supports.contains(&banner.gacha_id)
            })
            .map(|banner| {
                support_event(
                    banner,
                    &support_names,
                    &support_card_names,
                    &confirmed_dates,
                    &unique_anchors,
                    observed_rate,
                )
            }),
    );
    events.extend(
        additional_gacha_banners
            .iter()
            .filter(|banner| match banner.kind {
                AdditionalGachaKind::Character => {
                    !confirmed_dates.isHiddenBanner(ConfirmedCsvKind::Character, banner.gacha_id)
                        && !confirmed_dates
                            .skipped_characters
                            .contains(&banner.gacha_id)
                        && !confirmed_dates
                            .absorbed_characters
                            .contains(&banner.gacha_id)
                }
                AdditionalGachaKind::Support => {
                    !confirmed_dates.isHiddenBanner(ConfirmedCsvKind::Support, banner.gacha_id)
                        && !confirmed_dates.skipped_supports.contains(&banner.gacha_id)
                        && !confirmed_dates.absorbed_supports.contains(&banner.gacha_id)
                }
                AdditionalGachaKind::Paid => {
                    !confirmed_dates.isHiddenBanner(ConfirmedCsvKind::Paid, banner.gacha_id)
                }
                AdditionalGachaKind::Unknown => true,
            })
            .filter_map(|banner| {
                additional_gacha_event(
                    banner,
                    &character_names,
                    &support_names,
                    &support_card_names,
                    &confirmed_dates,
                    &unique_anchors,
                    observed_rate,
                )
            }),
    );
    events.extend(paid_events(
        &timeline_paid_banners,
        &character_names,
        &support_names,
        &support_card_names,
        &confirmed_dates,
        &unique_anchors,
        observed_rate,
    )?);
    events.extend(
        timeline_story_events
            .iter()
            .filter(|event| {
                !confirmed_dates.isHidden(ConfirmedCsvKind::Story, &image_key(&event.image))
            })
            .map(|event| {
                story_event(
                    event,
                    &confirmed_dates,
                    &unique_anchors,
                    &family_adjustments,
                    observed_rate,
                )
            }),
    );
    events.extend(
        timeline_champions_meetings
            .iter()
            .filter(|event| {
                !confirmed_dates.isHidden(ConfirmedCsvKind::Champions, &champions_key(event.index))
            })
            .map(|event| {
                champions_meeting_event(
                    event,
                    &confirmed_dates,
                    &unique_anchors,
                    &family_adjustments,
                    observed_rate,
                )
            }),
    );
    events.extend(
        timeline_legend_races
            .iter()
            .filter(|event| {
                !confirmed_dates.isHidden(ConfirmedCsvKind::Legend, &legend_key(event.index))
            })
            .map(|event| {
                legend_race_event(
                    event,
                    &confirmed_dates,
                    &unique_anchors,
                    &family_adjustments,
                    observed_rate,
                )
            }),
    );
    events.extend(
        timeline_campaigns
            .iter()
            .filter(|event| !confirmed_dates.isHiddenCampaign(event))
            .map(|event| {
                campaign_event(
                    event,
                    &confirmed_dates,
                    &unique_anchors,
                    &family_adjustments,
                    observed_rate,
                )
            }),
    );
    events.extend(
        news_timeline_events
            .iter()
            .filter(|event| !confirmed_dates.isHiddenNewsEvent(event))
            .map(|event| {
                news_timeline_event(
                    event,
                    &confirmed_dates,
                    &unique_anchors,
                    &family_adjustments,
                    observed_rate,
                )
            }),
    );

    attach_umapyoi_urls(&mut events, &confirmed_dates)?;
    annotate_rerun_banners(&mut events);
    align_paid_banners_with_releases(&mut events, observed_rate);
    apply_closed_schedule_adjustment(&mut events, &confirmed_dates);
    apply_grouped_event_adjustment(&mut events);
    let calendar_likelihood_model = CalendarLikelihoodModel::from_events(&events);
    annotate_calendar_likelihoods(&mut events, &calendar_likelihood_model);
    let anniversaries = timeline_anniversaries(
        &events,
        &confirmed_dates,
        &anniversary_anchors,
        anniversary_rate,
    );

    events.sort_by(|a, b| {
        a.global_release_date
            .cmp(&b.global_release_date)
            .then_with(|| a.jp_release_date.cmp(&b.jp_release_date))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Attach merged gacha IDs onto events temporarily via gacha_ids? No: keep preliminary summary
    // self-contained using confirmed_dates.merged_*_gachas when building the diff.
    let mut merged_by_primary: BTreeMap<(BannerTimelineEventType, i64), Vec<i64>> = BTreeMap::new();
    for (&primary, absorbed) in &confirmed_dates.merged_character_gachas {
        merged_by_primary.insert(
            (BannerTimelineEventType::CharacterBanner, primary),
            absorbed.clone(),
        );
    }
    for (&primary, absorbed) in &confirmed_dates.merged_support_gachas {
        merged_by_primary.insert(
            (BannerTimelineEventType::SupportCardBanner, primary),
            absorbed.clone(),
        );
    }
    for event in &mut events {
        if let Some(gacha_id) = event.gacha_id {
            if let Some(absorbed) = merged_by_primary.get(&(event.event_type, gacha_id)) {
                if event.is_preliminary {
                    event.preliminary_changes = Some(PreliminaryEventChanges {
                        estimated_release_date: None,
                        estimated_end_date: None,
                        release_date_shift_days: None,
                        estimated_duration_days: None,
                        added_pickup_card_ids: Vec::new(),
                        removed_pickup_card_ids: Vec::new(),
                        merged_events: absorbed
                            .iter()
                            .map(|&merged_id| PreliminaryMergedEvent {
                                event_id: String::new(),
                                gacha_id: merged_id,
                                title: String::new(),
                                estimated_release_date: event.global_release_date,
                                pickup_card_ids: Vec::new(),
                            })
                            .collect(),
                        preliminary_free_pulls: None,
                    });
                }
            }
        }
    }

    Ok(BannerTimeline {
        version: TIMELINE_ALGORITHM_VERSION,
        calculation: TimelineCalculation {
            jp_launch_date: jp_launch_date(),
            global_launch_date: global_launch_date(),
            fallback_acceleration_rate: FALLBACK_ACCELERATION_RATE,
            observed_acceleration_rate: round_rate(observed_rate),
            confirmed_anchor_count: unique_anchors.len(),
            character_banner_month_count_likelihoods: calendar_likelihood_model
                .month_count_likelihoods
                .clone(),
            character_banner_gap_likelihoods: calendar_likelihood_model
                .character_gap_likelihoods
                .clone(),
            character_banner_weekday_likelihoods: calendar_likelihood_model
                .weekday_likelihoods
                .clone(),
            character_banner_month_day_likelihoods: calendar_likelihood_model
                .month_day_likelihoods
                .clone(),
            event_type_calendar_likelihoods: calendar_likelihood_model
                .event_type_likelihoods
                .clone(),
            latest_closed_global_month: latest_closed_global_month
                .map(|(year, month)| format!("{year:04}-{month:02}")),
            unconfirmed_schedule_floor,
            latest_confirmed_jp_date: latest_anchor.as_ref().map(|anchor| anchor.jp),
            latest_confirmed_global_date: latest_anchor.map(|anchor| anchor.global),
        },
        anniversaries,
        card_names: events
            .iter()
            .flat_map(|event| &event.pickup_card_ids)
            .map(|card_id| (*card_id, active_names.card(*card_id)))
            // Select gachas list placeholder slots, which name nothing.
            .filter(|(_, card_names)| *card_names != crate::jp_names::CardNames::default())
            .collect(),
        events,
        preliminary: None,
    })
}

#[allow(non_snake_case)]
fn annotatePreliminaryChanges(
    baseline: &BannerTimeline,
    preliminary: &mut BannerTimeline,
    early: &PreliminaryMasterInput<'_>,
) {
    let baseline_by_id: BTreeMap<&str, &BannerTimelineEvent> = baseline
        .events
        .iter()
        .map(|event| (event.id.as_str(), event))
        .collect();
    let baseline_by_gacha: BTreeMap<(BannerTimelineEventType, i64), &BannerTimelineEvent> =
        baseline
            .events
            .iter()
            .filter_map(|event| Some(((event.event_type, event.gacha_id?), event)))
            .collect();

    let mut preliminary_event_ids = Vec::new();
    let mut merged_event_ids = Vec::new();

    for event in &mut preliminary.events {
        if !event.is_preliminary {
            continue;
        }

        let base = baseline_by_id.get(event.id.as_str()).copied();
        let placeholder_merges = event
            .preliminary_changes
            .take()
            .map(|changes| changes.merged_events)
            .unwrap_or_default();

        let mut merged_events = Vec::new();
        for placeholder in placeholder_merges {
            if let Some(absorbed) = baseline_by_gacha.get(&(event.event_type, placeholder.gacha_id))
            {
                merged_event_ids.push(absorbed.id.clone());
                merged_events.push(PreliminaryMergedEvent {
                    event_id: absorbed.id.clone(),
                    gacha_id: placeholder.gacha_id,
                    title: absorbed.title.clone(),
                    estimated_release_date: absorbed.global_release_date,
                    pickup_card_ids: absorbed.pickup_card_ids.clone(),
                });
            }
        }

        let estimated_release_date = base
            .map(|base| base.global_release_date)
            .filter(|&date| date != event.global_release_date);
        let estimated_end_date = base
            .map(|base| base.estimated_end_date)
            .filter(|&date| date != event.estimated_end_date);
        let release_date_shift_days = base
            .map(|base| days_between(base.global_release_date, event.global_release_date))
            .filter(|&shift| shift != 0);
        let estimated_duration_days = base
            .map(|base| base.banner_duration_days)
            .filter(|&days| days != event.banner_duration_days);

        let base_pickups: BTreeSet<i64> = base
            .map(|base| base.pickup_card_ids.iter().copied().collect())
            .unwrap_or_default();
        let current_pickups: BTreeSet<i64> = event.pickup_card_ids.iter().copied().collect();
        let added_pickup_card_ids: Vec<i64> = event
            .pickup_card_ids
            .iter()
            .copied()
            .filter(|id| !base_pickups.contains(id))
            .collect();
        let removed_pickup_card_ids: Vec<i64> = base
            .map(|base| {
                base.pickup_card_ids
                    .iter()
                    .copied()
                    .filter(|id| !current_pickups.contains(id))
                    .collect()
            })
            .unwrap_or_default();

        let preliminary_free_pulls = event
            .gacha_id
            .and_then(|gacha_id| early.free_pulls.get(&gacha_id).copied())
            .filter(|&pulls| pulls > 0);

        preliminary_event_ids.push(event.id.clone());
        let has_changes = estimated_release_date.is_some()
            || estimated_end_date.is_some()
            || release_date_shift_days.is_some()
            || estimated_duration_days.is_some()
            || !added_pickup_card_ids.is_empty()
            || !removed_pickup_card_ids.is_empty()
            || !merged_events.is_empty()
            || preliminary_free_pulls.is_some();
        if has_changes {
            event.preliminary_changes = Some(PreliminaryEventChanges {
                estimated_release_date,
                estimated_end_date,
                release_date_shift_days,
                estimated_duration_days,
                added_pickup_card_ids,
                removed_pickup_card_ids,
                merged_events,
                preliminary_free_pulls,
            });
        }
    }

    preliminary.preliminary =
        (!preliminary_event_ids.is_empty()).then(|| PreliminaryTimelineSummary {
            resource_version: early.meta.resource_version.clone(),
            detected_at: early.meta.detected_at.clone(),
            cdn_last_modified: early.meta.last_modified.clone(),
            event_ids: preliminary_event_ids,
            merged_event_ids,
        });
}

#[allow(non_snake_case)]
fn loadGachaFreePulls(connection: &Connection) -> Result<BTreeMap<i64, i64>> {
    if !timeline_table_exists(connection, "gacha_free_campaign")? {
        return Ok(BTreeMap::new());
    }
    let mut statement = connection.prepare(
        "SELECT gacha_id, target_draw_type, start_date, end_date FROM gacha_free_campaign",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut pulls = BTreeMap::new();
    for row in rows {
        let (gacha_id, draws_per_day, start, end) = row?;
        let days = ((end - start).max(0) + 86_399) / 86_400;
        *pulls.entry(gacha_id).or_default() += days.max(1) * draws_per_day.max(0);
    }
    Ok(pulls)
}

fn character_event(
    banner: &TimelineCharacterBanner,
    character_names: &BTreeMap<i64, String>,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> BannerTimelineEvent {
    let names = banner
        .pickup_card_ids
        .iter()
        .map(|card_id| character_name_for_card(*card_id, character_names))
        .collect::<Vec<_>>();
    let confirmed_global_date = confirmed_dates.character.get(&banner.gacha_id).copied();
    let is_preliminary = confirmed_global_date.is_some()
        && confirmed_dates
            .preliminary_characters
            .contains(&banner.gacha_id);
    let prediction = calculateGlobalDateWithStatus(
        banner.start_at,
        confirmed_global_date,
        is_preliminary,
        anchors,
        observed_rate,
    );
    let duration = banner_duration_days(banner.start_at, banner.end_at);
    let banner_id = banner.gacha_id.to_string();
    let (estimated_end_date, banner_duration_days) = event_end_date(
        prediction.global_date,
        duration,
        reset_end_adjustment(prediction.global_date, duration),
        confirmed_dates
            .character_end_dates
            .get(&banner.gacha_id)
            .copied(),
    );

    BannerTimelineEvent {
        id: format!("banner-{}", image_stem(&banner.image)),
        event_type: BannerTimelineEventType::CharacterBanner,
        source: "character",
        global_mission_event_id: None,
        gacha_id: Some(banner.gacha_id),
        gacha_ids: Vec::new(),
        gacha_type: Some(3),
        gacha_type_name: Some(gacha_type_name(3)),
        card_type: Some("character".to_string()),
        year: Some(banner.year),
        image: banner.image.clone(),
        image_path: Some(banner.image_path.clone()),
        title: title_from_names(&names, "Character Banner"),
        description: None,
        jp_release_date: banner.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days,
        tags: vec!["character-banner"],
        pickup_card_ids: banner.pickup_card_ids.clone(),
        related_characters: names,
        related_support_cards: Vec::new(),
        related_support_card_names: Vec::new(),
        gametora_url: Some(format!(
            "https://gametora.com/umamusume/gacha/history?server=ja&year={}&type=char#{}",
            banner.year, banner_id
        )),
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn support_event(
    banner: &TimelineSupportBanner,
    support_names: &BTreeMap<i64, String>,
    support_card_names: &BTreeMap<i64, String>,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> BannerTimelineEvent {
    let names = banner
        .pickup_card_ids
        .iter()
        .map(|card_id| support_name_for_card(*card_id, support_names))
        .collect::<Vec<_>>();
    let card_names = banner
        .pickup_card_ids
        .iter()
        .filter_map(|card_id| support_card_specific_name_for_card(*card_id, support_card_names))
        .collect::<Vec<_>>();
    let confirmed_global_date = confirmed_dates.support.get(&banner.gacha_id).copied();
    let is_preliminary = confirmed_global_date.is_some()
        && confirmed_dates
            .preliminary_supports
            .contains(&banner.gacha_id);
    let prediction = calculateGlobalDateWithStatus(
        banner.start_at,
        confirmed_global_date,
        is_preliminary,
        anchors,
        observed_rate,
    );
    let duration = banner_duration_days(banner.start_at, banner.end_at);
    let banner_id = banner.gacha_id.to_string();
    let (estimated_end_date, banner_duration_days) = event_end_date(
        prediction.global_date,
        duration,
        reset_end_adjustment(prediction.global_date, duration),
        confirmed_dates
            .support_end_dates
            .get(&banner.gacha_id)
            .copied(),
    );

    BannerTimelineEvent {
        id: format!("support-banner-{}", image_stem(&banner.image)),
        event_type: BannerTimelineEventType::SupportCardBanner,
        source: "support",
        global_mission_event_id: None,
        gacha_id: Some(banner.gacha_id),
        gacha_ids: Vec::new(),
        gacha_type: Some(3),
        gacha_type_name: Some(gacha_type_name(3)),
        card_type: Some("support".to_string()),
        year: Some(banner.year),
        image: banner.image.clone(),
        image_path: Some(banner.image_path.clone()),
        title: title_from_names(&names, "Support Card Banner"),
        description: None,
        jp_release_date: banner.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days,
        tags: vec!["support-banner"],
        pickup_card_ids: banner.pickup_card_ids.clone(),
        related_characters: Vec::new(),
        related_support_cards: names,
        related_support_card_names: card_names,
        gametora_url: Some(format!(
            "https://gametora.com/umamusume/gacha/history?server=ja&year={}&type=sup#{}",
            banner.year, banner_id
        )),
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn additional_gacha_event(
    banner: &AdditionalGachaBanner,
    character_names: &BTreeMap<i64, String>,
    support_names: &BTreeMap<i64, String>,
    support_card_names: &BTreeMap<i64, String>,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> Option<BannerTimelineEvent> {
    let (
        event_type,
        default_card_type,
        source,
        tag,
        confirmed_global_date,
        is_preliminary,
        end_override,
    ) = match banner.kind {
        AdditionalGachaKind::Character => (
            BannerTimelineEventType::CharacterBanner,
            "character",
            "umapyoi_news_character",
            "character-banner",
            confirmed_dates.character.get(&banner.gacha_id).copied(),
            confirmed_dates
                .preliminary_characters
                .contains(&banner.gacha_id),
            confirmed_dates
                .character_end_dates
                .get(&banner.gacha_id)
                .copied(),
        ),
        AdditionalGachaKind::Support => (
            BannerTimelineEventType::SupportCardBanner,
            "support",
            "umapyoi_news_support",
            "support-banner",
            confirmed_dates.support.get(&banner.gacha_id).copied(),
            confirmed_dates
                .preliminary_supports
                .contains(&banner.gacha_id),
            confirmed_dates
                .support_end_dates
                .get(&banner.gacha_id)
                .copied(),
        ),
        AdditionalGachaKind::Paid => (
            BannerTimelineEventType::PaidBanner,
            "paid",
            "umapyoi_news_paid",
            "paid-banner",
            confirmed_dates.paid.get(&banner.gacha_id).copied(),
            confirmed_dates.preliminary_paid.contains(&banner.gacha_id),
            confirmed_dates
                .paid_end_dates
                .get(&banner.gacha_id)
                .copied(),
        ),
        AdditionalGachaKind::Unknown => return None,
    };
    let is_preliminary = confirmed_global_date.is_some() && is_preliminary;
    let card_type = banner.card_type.as_deref().unwrap_or(default_card_type);
    let prediction = calculateGlobalDateWithStatus(
        banner.start_at,
        confirmed_global_date,
        is_preliminary,
        anchors,
        observed_rate,
    );
    let (estimated_end_date, banner_duration_days) =
        event_end_date(prediction.global_date, 10, 0, end_override);
    let gacha_type = banner.gacha_type.or_else(|| {
        matches!(
            banner.kind,
            AdditionalGachaKind::Character | AdditionalGachaKind::Support
        )
        .then_some(3)
    });
    let mut related_support_cards = if card_type == "support" {
        banner
            .pickup_card_ids
            .iter()
            .map(|card_id| support_name_for_card(*card_id, support_names))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if card_type == "support" && related_support_cards.is_empty() {
        related_support_cards = banner.related_support_names.clone();
    }
    let related_support_card_names = if card_type == "support" {
        banner
            .pickup_card_ids
            .iter()
            .filter_map(|card_id| support_card_specific_name_for_card(*card_id, support_card_names))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut tags = vec![tag, "umapyoi-news"];
    if banner.is_rerun {
        tags.push("rerun-banner");
    }
    if banner.is_scenario {
        tags.push("scenario-banner");
    }
    let related_characters = if card_type == "character" && !banner.pickup_card_ids.is_empty() {
        banner
            .pickup_card_ids
            .iter()
            .map(|card_id| character_name_for_card(*card_id, character_names))
            .collect()
    } else {
        banner.related_character_names.clone()
    };
    let display_names = match card_type {
        "character" => related_characters.clone(),
        "support" => related_support_cards.clone(),
        _ => Vec::new(),
    };
    let title = if display_names.is_empty() {
        additional_gacha_title(banner, card_type)
    } else {
        title_from_names(&display_names, &additional_gacha_title(banner, card_type))
    };
    Some(BannerTimelineEvent {
        id: format!("umapyoi-gacha-{}", banner.gacha_id),
        event_type,
        source,
        global_mission_event_id: None,
        gacha_id: Some(banner.gacha_id),
        gacha_ids: Vec::new(),
        gacha_type,
        gacha_type_name: gacha_type.map(gacha_type_name),
        card_type: Some(card_type.to_string()),
        year: Some(banner.start_at.year()),
        image: banner.image_url.clone(),
        image_path: (!banner.image_url.is_empty()).then(|| additional_gacha_asset_path(banner)),
        title,
        description: banner.description.clone(),
        jp_release_date: banner.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days,
        tags,
        pickup_card_ids: banner.pickup_card_ids.clone(),
        related_characters,
        related_support_cards,
        related_support_card_names,
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    })
}

fn additional_gacha_title(banner: &AdditionalGachaBanner, card_type: &str) -> String {
    match banner.gacha_type {
        Some(11) => "Twinkle Collection".to_string(),
        Some(15) => "Select Pickup Stamp Sheet".to_string(),
        Some(14) => "Select Step-Up".to_string(),
        Some(12) => "Pick 2 Support Card Gacha".to_string(),
        Some(5)
            if card_type == "character"
                && banner.title.to_lowercase().contains("summer vacation") =>
        {
            "★3 Guaranteed Summer Vacation".to_string()
        }
        Some(5) if banner.is_scenario && card_type == "support" => {
            "SSR Guaranteed New Training Scenario".to_string()
        }
        Some(5) if banner.is_scenario && card_type == "character" => {
            "★3 Guaranteed New Training Scenario".to_string()
        }
        Some(5) if card_type == "support" => "SSR Guaranteed".to_string(),
        Some(5) if card_type == "character" => "★3 Guaranteed".to_string(),
        _ if banner.is_scenario && card_type == "support" => {
            "New Training Scenario Support Gacha".to_string()
        }
        _ if card_type == "character" => "Character Pickup".to_string(),
        _ if card_type == "support" => "Support Card Pickup".to_string(),
        _ => banner.title.trim().trim_matches('!').to_string(),
    }
}

fn gacha_type_name(gacha_type: i64) -> &'static str {
    match gacha_type {
        1 => "standard_pool",
        2 => "makeup_debut",
        3 => "standard_pickup",
        5 => "guaranteed",
        10 => "group_select",
        11 => "twinkle_collection",
        12 => "pick_2",
        13 => "special_guaranteed",
        14 => "select_step_up",
        15 => "stamp_sheet",
        _ => "unknown",
    }
}

fn annotate_rerun_banners(events: &mut [BannerTimelineEvent]) {
    let mut first_release_by_card: BTreeMap<(String, i64), DateTime<Utc>> = BTreeMap::new();

    for event in events.iter().filter(|event| rerun_candidate(event)) {
        let Some(card_type) = event.card_type.as_ref() else {
            continue;
        };
        for card_id in &event.pickup_card_ids {
            first_release_by_card
                .entry((card_type.clone(), *card_id))
                .and_modify(|date| *date = (*date).min(event.jp_release_date))
                .or_insert(event.jp_release_date);
        }
    }

    for event in events.iter_mut().filter(|event| rerun_candidate(event)) {
        let explicitly_rerun = event.gacha_type == Some(12) || event.tags.contains(&"rerun-banner");
        let historical_rerun = event.card_type.as_ref().is_some_and(|card_type| {
            !event.pickup_card_ids.is_empty()
                && event.pickup_card_ids.iter().all(|card_id| {
                    first_release_by_card
                        .get(&(card_type.clone(), *card_id))
                        .is_some_and(|first_release| *first_release < event.jp_release_date)
                })
        });

        if (explicitly_rerun || historical_rerun) && !event.tags.contains(&"rerun-banner") {
            event.tags.push("rerun-banner");
        }
    }
}

fn rerun_candidate(event: &BannerTimelineEvent) -> bool {
    matches!(
        event.event_type,
        BannerTimelineEventType::CharacterBanner | BannerTimelineEventType::SupportCardBanner
    ) && matches!(event.gacha_type, Some(3 | 11 | 12))
}

fn attach_umapyoi_urls(
    events: &mut [BannerTimelineEvent],
    confirmed_dates: &ConfirmedDateLookup,
) -> Result<()> {
    let global: crate::global_news::GlobalNewsArchive =
        serde_json::from_slice(&store::bytes(StoreFile::GlobalNewsArchive))?;
    let archive: serde_json::Value =
        serde_json::from_slice(&store::bytes(StoreFile::UmapyoiArchive))
            .context("failed to parse umapyoi archive for timeline source links")?;
    let posts = archive
        .get("news")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let by_id = posts
        .iter()
        .filter_map(|post| Some((post.get("post_id")?.as_i64()?, post)))
        .collect::<BTreeMap<_, _>>();
    let mut by_gacha_id = BTreeMap::new();
    for post in &posts {
        for banner in post
            .get("gacha_banners")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(gacha_id) = banner.get("gacha_id").and_then(serde_json::Value::as_i64) {
                by_gacha_id.insert(gacha_id, post);
            }
        }
    }

    for event in events {
        // Cup names repeat with different courses. Match the Global edition's
        // release window, never borrow artwork from another year's cup.
        if event.is_confirmed && event.event_type == BannerTimelineEventType::ChampionsMeeting {
            let title = normalized_timeline_title(&event.title);
            let matched = global
                .posts
                .iter()
                .filter_map(|post| {
                    let raw = &post.snapshots.last()?.raw;
                    let post_title = normalized_timeline_title(raw.get("title")?.as_str()?);
                    let posted = DateTime::from_timestamp(raw.get("post_at")?.as_i64()?, 0)?;
                    let delta = (posted - event.global_release_date).num_hours();
                    let image = raw.get("image")?.as_str()?;
                    (post_title.contains("champions meeting")
                        && post_title.contains(&title)
                        && !title.is_empty()
                        && (-48..=240).contains(&delta)
                        && image.starts_with("https://assets-webview-umamusume-en.akamaized.net/"))
                    .then_some((
                        post_title.contains("is here"),
                        -delta.abs(),
                        post.announce_id,
                        image,
                    ))
                })
                .max_by_key(|(race_notice, proximity, id, _)| (*race_notice, *proximity, *id));
            if let Some((_, _, id, image)) = matched {
                event.image = image.to_string();
                event.image_path = Some(format!(
                    "assets/timeline-images/events/champions-meeting/global-{id}.webp"
                ));
                event.umapyoi_url = Some(crate::global_news::umapyoi_en_page_url(id));
                continue;
            }
        }
        let direct_post_id = announcement_post_id(&event.image);
        let direct = direct_post_id
            .and_then(|post_id| by_id.get(&post_id).copied())
            .or_else(|| {
                event
                    .gacha_id
                    .and_then(|gacha_id| by_gacha_id.get(&gacha_id).copied())
            });
        let matched = direct.or_else(|| best_umapyoi_post_for_event(event, &posts));
        let matched_post_id =
            direct_post_id.or_else(|| matched.and_then(|post| post.get("post_id")?.as_i64()));
        event.umapyoi_url = matched_post_id
            .filter(|post_id| {
                event.is_confirmed && confirmed_dates.global_news.contains_key(post_id)
            })
            .map(crate::global_news::umapyoi_en_page_url)
            .or_else(|| {
                matched
                    .and_then(|post| post.get("page_url"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|url| url.starts_with("https://umapyoi.net/news/"))
                    .map(str::to_string)
            });
    }
    Ok(())
}

fn announcement_post_id(url: &str) -> Option<i64> {
    url.split("/announce/")
        .nth(1)?
        .split('/')
        .next()?
        .parse()
        .ok()
}

fn best_umapyoi_post_for_event<'a>(
    event: &BannerTimelineEvent,
    posts: &'a [serde_json::Value],
) -> Option<&'a serde_json::Value> {
    let expected_type = match event.event_type {
        BannerTimelineEventType::StoryEvent => "story_event",
        BannerTimelineEventType::ChampionsMeeting => "champions_meeting",
        BannerTimelineEventType::LegendRace => "legend_race",
        BannerTimelineEventType::Campaign => "campaign",
        BannerTimelineEventType::LeagueOfHeroes => "league_of_heroes",
        BannerTimelineEventType::MastersChallenge => "masters_challenge",
        BannerTimelineEventType::TrainerSkillsTest => "trainer_skills_test",
        BannerTimelineEventType::FactorResearch => "factor_research",
        BannerTimelineEventType::StrongestTeam => "strongest_team",
        BannerTimelineEventType::RacingCarnival => "racing_carnival",
        BannerTimelineEventType::ScenarioRelease => "training_scenario",
        _ => return None,
    };
    let event_family = campaign_link_family(&event.title);
    let mut candidates = Vec::new();
    for post in posts {
        let Some(event_types) = post
            .get("event_types")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        if !event_types
            .iter()
            .any(|value| value.as_str() == Some(expected_type))
        {
            continue;
        }
        let Some(posted_at) = post
            .get("posted_at")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| {
                DateTime::parse_from_rfc3339(value)
                    .ok()
                    .map(|date| date.with_timezone(&Utc))
            })
        else {
            continue;
        };
        let delta_days = (posted_at - event.jp_release_date).num_seconds().abs() / 86_400;
        let post_title = post
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();

        let score = if event.event_type == BannerTimelineEventType::Campaign {
            let Some(family) = event_family else { continue };
            if campaign_link_family(post_title) != Some(family)
                || posted_at > event.jp_release_date + Duration::days(2)
                || event.jp_release_date > posted_at + Duration::days(56)
            {
                continue;
            }
            200 - delta_days
        } else {
            if delta_days > 2 {
                continue;
            }
            let similarity = timeline_title_similarity(&event.title, post_title) as i64;
            let dedicated_story = event.event_type == BannerTimelineEventType::StoryEvent
                && event_types.len() == 1
                && event_types[0].as_str() == Some("story_event")
                && post
                    .get("images")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|image| image.get("url").and_then(serde_json::Value::as_str))
                    .any(|url| url.contains("banner_301") || url.contains("header_301"));
            if similarity == 0 && !dedicated_story {
                continue;
            }
            similarity * 10 + if dedicated_story { 30 } else { 0 } - delta_days
        };
        candidates.push((
            score,
            post.get("post_id")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
            post,
        ));
    }
    candidates
        .into_iter()
        .max_by_key(|(score, post_id, _)| (*score, *post_id))
        .map(|(_, _, post)| post)
}

pub(crate) fn normalized_timeline_title(value: &str) -> String {
    value
        .to_ascii_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn timeline_title_similarity(left: &str, right: &str) -> usize {
    const IGNORED: &[&str] = &[
        "the", "a", "an", "is", "are", "now", "here", "held", "event", "campaign", "missions",
        "mission", "race", "live", "underway",
    ];
    let left = normalized_timeline_title(left)
        .split_whitespace()
        .filter(|token| !IGNORED.contains(token))
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    let right = normalized_timeline_title(right)
        .split_whitespace()
        .filter(|token| !IGNORED.contains(token))
        .map(str::to_string)
        .collect::<BTreeSet<_>>();
    left.intersection(&right).count()
}

fn campaign_link_family(value: &str) -> Option<&'static str> {
    let title = normalized_timeline_title(value);
    if title.contains("anniversary") {
        Some("anniversary")
    } else if title
        .split_whitespace()
        .any(|token| token == "g1" || token == "gi")
    {
        Some("g1")
    } else if title.contains("golshi") || title.contains("gw special") {
        Some("golshi")
    } else if title.contains("training the trainer") || title.contains("tracen special") {
        Some("training-the-trainer")
    } else if title.contains("release celebration") {
        Some("release-celebration")
    } else if title.contains("uma sanpo") || title.contains("uma outing") {
        Some("uma-outing")
    } else if title.contains("christmas campaign") || title.contains("holiday celebration") {
        Some("holiday-celebration")
    } else {
        None
    }
}

fn additional_gacha_asset_path(banner: &AdditionalGachaBanner) -> String {
    let family = match banner.kind {
        AdditionalGachaKind::Character => "character",
        AdditionalGachaKind::Support => "support",
        AdditionalGachaKind::Paid => "paid",
        AdditionalGachaKind::Unknown => "unknown",
    };
    format!(
        "assets/timeline-images/gacha/{family}/{}.webp",
        banner.gacha_id
    )
}

fn news_event_asset_path(event: &NewsTimelineEvent) -> String {
    let family = match event.kind {
        NewsTimelineKind::ChampionsMeeting => "champions-meeting",
        NewsTimelineKind::TrainingScenario => "training-scenario",
        NewsTimelineKind::LeagueOfHeroes => "league-of-heroes",
        NewsTimelineKind::MastersChallenge => "masters-challenge",
        NewsTimelineKind::TrainerSkillsTest => "trainer-skills-test",
        NewsTimelineKind::FactorResearch => "factor-research",
        NewsTimelineKind::StrongestTeam => "strongest-team",
        NewsTimelineKind::RacingCarnival => "racing-carnival",
        NewsTimelineKind::UmaSanpo => "uma-sanpo",
        NewsTimelineKind::HolidayCelebration => "holiday-celebration",
        NewsTimelineKind::Campaign => "campaign",
    };
    format!(
        "assets/timeline-images/events/{family}/{}.webp",
        event.source_post_id
    )
}

fn news_timeline_event(
    event: &NewsTimelineEvent,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    family_adjustments: &FamilyAdjustmentModels,
    observed_rate: f64,
) -> BannerTimelineEvent {
    let (event_type, source, tag) = match event.kind {
        NewsTimelineKind::ChampionsMeeting => (
            BannerTimelineEventType::ChampionsMeeting,
            "champions_meeting_news",
            "champions-meeting",
        ),
        NewsTimelineKind::TrainingScenario => (
            BannerTimelineEventType::ScenarioRelease,
            "training_scenario",
            "training-scenario",
        ),
        NewsTimelineKind::LeagueOfHeroes => (
            BannerTimelineEventType::LeagueOfHeroes,
            "league_of_heroes",
            "league-of-heroes",
        ),
        NewsTimelineKind::MastersChallenge => (
            BannerTimelineEventType::MastersChallenge,
            "masters_challenge",
            "masters-challenge",
        ),
        NewsTimelineKind::TrainerSkillsTest => (
            BannerTimelineEventType::TrainerSkillsTest,
            "trainer_skills_test",
            "trainer-skills-test",
        ),
        NewsTimelineKind::FactorResearch => (
            BannerTimelineEventType::FactorResearch,
            "factor_research",
            "factor-research",
        ),
        NewsTimelineKind::StrongestTeam => (
            BannerTimelineEventType::StrongestTeam,
            "strongest_team",
            "strongest-team",
        ),
        NewsTimelineKind::RacingCarnival => (
            BannerTimelineEventType::RacingCarnival,
            "racing_carnival",
            "racing-carnival",
        ),
        NewsTimelineKind::UmaSanpo => (
            BannerTimelineEventType::Campaign,
            "campaign_news",
            "uma-outing",
        ),
        NewsTimelineKind::HolidayCelebration => (
            BannerTimelineEventType::Campaign,
            "campaign_news",
            "holiday-celebration",
        ),
        NewsTimelineKind::Campaign => (
            BannerTimelineEventType::Campaign,
            "campaign_news",
            "campaign",
        ),
    };
    let csv_override = csvNewsEventDates(event, confirmed_dates);
    let confirmed_global_date = confirmed_news_event_date(event, confirmed_dates);
    let is_preliminary =
        confirmed_global_date.is_some() && isPreliminaryNewsEvent(event, confirmed_dates);
    let prediction = apply_family_adjustment(
        calculateGlobalDateWithStatus(
            event.start_at,
            confirmed_global_date,
            is_preliminary,
            anchors,
            observed_rate,
        ),
        event_type,
        event.start_at,
        family_adjustments,
    );
    let official_global = confirmed_dates.global_news.get(&event.source_post_id);
    let confirmed_global_end = match csv_override {
        Some((_, csv_end)) => csv_end,
        None => official_global
            .and_then(|metadata| metadata.end_at)
            .or_else(|| confirmed_news_event_end_date(event, confirmed_dates)),
    };
    let duration = confirmed_global_end
        .map(|end| banner_duration_days(prediction.global_date, end).max(1))
        .unwrap_or_else(|| banner_duration_days(event.start_at, event.end_at).max(1));
    let image = event.image_url.clone().unwrap_or_default();
    BannerTimelineEvent {
        id: format!("news-event-{}", event.key),
        event_type,
        source,
        global_mission_event_id: None,
        gacha_id: None,
        gacha_ids: Vec::new(),
        gacha_type: None,
        gacha_type_name: None,
        card_type: None,
        year: None,
        image: image.clone(),
        image_path: (!image.is_empty()).then(|| news_event_asset_path(event)),
        title: official_global
            .map(|metadata| metadata.title.clone())
            .unwrap_or_else(|| event.title.clone()),
        description: official_global
            .and_then(|metadata| metadata.description.clone())
            .or_else(|| event.description.clone()),
        jp_release_date: event.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date: confirmed_global_end
            .unwrap_or_else(|| calculate_end_date(prediction.global_date, duration)),
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days: duration,
        tags: vec!["event", tag, "umapyoi-news"],
        pickup_card_ids: Vec::new(),
        related_characters: Vec::new(),
        related_support_cards: Vec::new(),
        related_support_card_names: Vec::new(),
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

#[allow(non_snake_case)]
fn newsEventCsvKind(kind: NewsTimelineKind) -> Option<ConfirmedCsvKind> {
    match kind {
        NewsTimelineKind::ChampionsMeeting => None,
        NewsTimelineKind::TrainingScenario => Some(ConfirmedCsvKind::TrainingScenario),
        NewsTimelineKind::LeagueOfHeroes => Some(ConfirmedCsvKind::LeagueOfHeroes),
        NewsTimelineKind::MastersChallenge => Some(ConfirmedCsvKind::MastersChallenge),
        NewsTimelineKind::TrainerSkillsTest => Some(ConfirmedCsvKind::TrainerSkillsTest),
        NewsTimelineKind::FactorResearch => Some(ConfirmedCsvKind::FactorResearch),
        NewsTimelineKind::StrongestTeam => Some(ConfirmedCsvKind::StrongestTeam),
        NewsTimelineKind::RacingCarnival => Some(ConfirmedCsvKind::RacingCarnival),
        NewsTimelineKind::UmaSanpo => Some(ConfirmedCsvKind::UmaSanpo),
        NewsTimelineKind::HolidayCelebration => Some(ConfirmedCsvKind::HolidayCelebration),
        NewsTimelineKind::Campaign => Some(ConfirmedCsvKind::Campaign),
    }
}

#[allow(non_snake_case)]
fn csvNewsEventDates(
    event: &NewsTimelineEvent,
    confirmed_dates: &ConfirmedDateLookup,
) -> Option<(DateTime<Utc>, Option<DateTime<Utc>>)> {
    if let Some(date) = confirmed_dates.news_events.get(&event.key).copied() {
        let end = newsEventCsvKind(event.kind)
            .and_then(|kind| confirmed_dates.csvEndDate(kind, &event.key));
        return Some((date, end));
    }
    if matches!(
        event.kind,
        NewsTimelineKind::UmaSanpo
            | NewsTimelineKind::HolidayCelebration
            | NewsTimelineKind::Campaign
    ) {
        let key = image_key(&event.key);
        if let Some(date) = confirmed_dates.csv_campaigns.get(&key).copied() {
            let end = confirmed_dates.csvEndDate(ConfirmedCsvKind::Campaign, &key);
            return Some((date, end));
        }
    }
    None
}

#[allow(non_snake_case)]
fn isPreliminaryNewsEvent(
    event: &NewsTimelineEvent,
    confirmed_dates: &ConfirmedDateLookup,
) -> bool {
    if csvNewsEventDates(event, confirmed_dates).is_some()
        || confirmed_dates
            .global_news
            .contains_key(&event.source_post_id)
    {
        return false;
    }
    matches!(
        event.kind,
        NewsTimelineKind::UmaSanpo
            | NewsTimelineKind::HolidayCelebration
            | NewsTimelineKind::Campaign
    ) && confirmed_dates
        .preliminary_campaign
        .contains(&image_key(&event.key))
}

fn confirmed_news_event_date(
    event: &NewsTimelineEvent,
    confirmed_dates: &ConfirmedDateLookup,
) -> Option<DateTime<Utc>> {
    csvNewsEventDates(event, confirmed_dates)
        .map(|(date, _)| date)
        .or_else(|| {
            confirmed_dates
                .global_news
                .get(&event.source_post_id)
                .map(|dates| dates.start_at)
        })
        .or_else(|| match event.kind {
            NewsTimelineKind::UmaSanpo
            | NewsTimelineKind::HolidayCelebration
            | NewsTimelineKind::Campaign => confirmed_dates
                .campaign
                .get(&image_key(&event.key))
                .copied(),
            _ => None,
        })
}

/// The end the Global master gives a campaign row.
fn confirmed_news_event_end_date(
    event: &NewsTimelineEvent,
    confirmed_dates: &ConfirmedDateLookup,
) -> Option<DateTime<Utc>> {
    match event.kind {
        NewsTimelineKind::UmaSanpo
        | NewsTimelineKind::HolidayCelebration
        | NewsTimelineKind::Campaign => confirmed_dates
            .confirmed_end_date(ConfirmedTimelineKind::Campaign, &image_key(&event.key)),
        _ => None,
    }
}

fn paid_events(
    banners: &[TimelinePaidBanner],
    character_names: &BTreeMap<i64, String>,
    support_names: &BTreeMap<i64, String>,
    support_card_names: &BTreeMap<i64, String>,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> Result<Vec<BannerTimelineEvent>> {
    let step_ups = crate::generators::planner::bundled_step_ups()?;
    let later_steps: BTreeSet<i64> = step_ups
        .values()
        .flat_map(|schedule| schedule.steps.iter().skip(1).map(|step| step.gacha_id))
        .collect();
    Ok(banners
        .iter()
        .filter(|banner| {
            !later_steps.contains(&banner.gacha_id)
                && !confirmed_dates.isHiddenBanner(ConfirmedCsvKind::Paid, banner.gacha_id)
        })
        .map(|banner| {
            let mut event = paid_event(
                banner,
                character_names,
                support_names,
                support_card_names,
                confirmed_dates,
                anchors,
                observed_rate,
            );
            if let Some(schedule) = step_ups.get(&banner.gacha_id) {
                event.title = format!(
                    "{} Select Step-Up",
                    if banner.card_type == "support" {
                        "SSR Support"
                    } else {
                        "3★ Character"
                    }
                );
                event.gacha_ids = schedule.steps.iter().map(|step| step.gacha_id).collect();
                if !confirmed_dates
                    .paid_end_dates
                    .contains_key(&banner.gacha_id)
                {
                    let duration = banner_duration_days(banner.start_at, banner.end_at);
                    event.banner_duration_days = duration;
                    event.estimated_end_date =
                        calculate_end_date(event.global_release_date, duration);
                }
            }
            event
        })
        .collect())
}

fn paid_event(
    banner: &TimelinePaidBanner,
    character_names: &BTreeMap<i64, String>,
    support_names: &BTreeMap<i64, String>,
    support_card_names: &BTreeMap<i64, String>,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> BannerTimelineEvent {
    let names = banner
        .pickup_card_ids
        .iter()
        .map(|card_id| {
            if banner.card_type == "character" {
                character_name_for_card(*card_id, character_names)
            } else {
                support_name_for_card(*card_id, support_names)
            }
        })
        .collect::<Vec<_>>();
    let support_card_names = if banner.card_type == "support" {
        banner
            .pickup_card_ids
            .iter()
            .filter_map(|card_id| support_card_specific_name_for_card(*card_id, support_card_names))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let confirmed_global_date = confirmed_dates.paid.get(&banner.gacha_id).copied();
    let is_preliminary = confirmed_global_date.is_some()
        && confirmed_dates.preliminary_paid.contains(&banner.gacha_id);
    let prediction = calculateGlobalDateWithStatus(
        banner.start_at,
        confirmed_global_date,
        is_preliminary,
        anchors,
        observed_rate,
    );
    let default_duration = banner_duration_days(banner.start_at, banner.end_at).max(14);
    let (estimated_end_date, duration) = match confirmed_dates
        .paid_end_dates
        .get(&banner.gacha_id)
        .copied()
    {
        Some(end_date) => (
            end_date,
            banner_duration_days(prediction.global_date, end_date).max(1),
        ),
        None => (
            calculate_end_date(prediction.global_date, default_duration),
            default_duration,
        ),
    };
    let title = if names.is_empty() {
        if banner.card_type == "character" {
            "Premium Character Banner".to_string()
        } else {
            "Premium Support Banner".to_string()
        }
    } else {
        title_from_names(&names, "Paid Banner")
    };

    BannerTimelineEvent {
        id: format!("paid-banner-{}", banner.gacha_id),
        event_type: BannerTimelineEventType::PaidBanner,
        source: "paid",
        global_mission_event_id: None,
        gacha_id: Some(banner.gacha_id),
        gacha_ids: Vec::new(),
        gacha_type: Some(banner.gacha_type),
        gacha_type_name: Some(gacha_type_name(banner.gacha_type)),
        card_type: Some(banner.card_type.to_string()),
        year: Some(banner.year),
        image: banner.image.clone(),
        image_path: Some(banner.image_path.clone()),
        title,
        description: None,
        jp_release_date: banner.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days: duration,
        tags: vec!["paid-banner"],
        pickup_card_ids: banner.pickup_card_ids.clone(),
        related_characters: if banner.card_type == "character" {
            names.clone()
        } else {
            Vec::new()
        },
        related_support_cards: if banner.card_type == "support" {
            names
        } else {
            Vec::new()
        },
        related_support_card_names: support_card_names,
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn story_event(
    event: &TimelineStoryEvent,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    family_adjustments: &FamilyAdjustmentModels,
    observed_rate: f64,
) -> BannerTimelineEvent {
    let key = image_key(&event.image);
    let confirmed_global_date = event
        .master_event_id
        .is_none()
        .then(|| confirmed_dates.story.get(&key).copied())
        .flatten();
    let is_preliminary =
        confirmed_global_date.is_some() && confirmed_dates.preliminary_story.contains(&key);
    let prediction = apply_family_adjustment(
        calculateGlobalDateWithStatus(
            event.start_at,
            confirmed_global_date,
            is_preliminary,
            anchors,
            observed_rate,
        ),
        BannerTimelineEventType::StoryEvent,
        event.start_at,
        family_adjustments,
    );
    let duration = banner_duration_days(event.start_at, event.end_at);
    let (estimated_end_date, banner_duration_days) = event_end_date(
        prediction.global_date,
        duration,
        reset_end_adjustment(prediction.global_date, duration),
        confirmed_global_date
            .and_then(|_| confirmed_dates.confirmed_end_date(ConfirmedTimelineKind::Story, &key)),
    );

    BannerTimelineEvent {
        id: event
            .master_event_id
            .map(|event_id| format!("story-event-master-{event_id}"))
            .unwrap_or_else(|| format!("story-event-{}", image_stem(&event.image))),
        event_type: BannerTimelineEventType::StoryEvent,
        source: "story",
        global_mission_event_id: None,
        gacha_id: None,
        gacha_ids: Vec::new(),
        gacha_type: None,
        gacha_type_name: None,
        card_type: None,
        year: None,
        image: event.image.clone(),
        image_path: (!event.image.is_empty())
            .then(|| format!("assets/images/story/{}", event.image)),
        title: event.event_name.clone(),
        description: None,
        jp_release_date: event.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days,
        tags: vec!["event", "story-event"],
        pickup_card_ids: Vec::new(),
        related_characters: Vec::new(),
        related_support_cards: Vec::new(),
        related_support_card_names: Vec::new(),
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn champions_meeting_event(
    event: &TimelineChampionsMeeting,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    family_adjustments: &FamilyAdjustmentModels,
    observed_rate: f64,
) -> BannerTimelineEvent {
    let key = champions_key(event.index);
    let confirmed_global_date = confirmed_dates.champions.get(&key).copied();
    let is_preliminary =
        confirmed_global_date.is_some() && confirmed_dates.preliminary_champions.contains(&key);
    let prediction = apply_family_adjustment(
        calculateGlobalDateWithStatus(
            event.start_at,
            confirmed_global_date,
            is_preliminary,
            anchors,
            observed_rate,
        ),
        BannerTimelineEventType::ChampionsMeeting,
        event.start_at,
        family_adjustments,
    );
    let (estimated_end_date, banner_duration_days) = event_end_date(
        prediction.global_date,
        event.schedule_days,
        reset_end_adjustment(prediction.global_date, event.schedule_days),
        confirmed_dates.confirmed_end_date(ConfirmedTimelineKind::Champions, &key),
    );
    let image_path = event.image_path.clone().or_else(|| {
        confirmed_global_date.map(|_| {
            format!(
                "assets/timeline-images/events/champions-meeting/confirmed-{}.webp",
                event.index
            )
        })
    });

    BannerTimelineEvent {
        id: format!("champions-meeting-{}", event.index),
        event_type: BannerTimelineEventType::ChampionsMeeting,
        source: "champions",
        global_mission_event_id: None,
        gacha_id: None,
        gacha_ids: Vec::new(),
        gacha_type: None,
        gacha_type_name: None,
        card_type: None,
        year: None,
        image: event.image_url.clone().unwrap_or_default(),
        image_path,
        title: event.name.clone(),
        description: champions_description(event),
        jp_release_date: event.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days,
        tags: vec!["champions-meeting"],
        pickup_card_ids: Vec::new(),
        related_characters: Vec::new(),
        related_support_cards: Vec::new(),
        related_support_card_names: Vec::new(),
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn legend_race_event(
    event: &TimelineLegendRace,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    family_adjustments: &FamilyAdjustmentModels,
    observed_rate: f64,
) -> BannerTimelineEvent {
    let key = legend_key(event.index);
    let confirmed_global_date = confirmed_dates.legend.get(&key).copied();
    let is_preliminary =
        confirmed_global_date.is_some() && confirmed_dates.preliminary_legend.contains(&key);
    let prediction = apply_family_adjustment(
        calculateGlobalDateWithStatus(
            event.start_at,
            confirmed_global_date,
            is_preliminary,
            anchors,
            observed_rate,
        ),
        BannerTimelineEventType::LegendRace,
        event.start_at,
        family_adjustments,
    );
    let duration = banner_duration_days(event.start_at, event.end_at);
    let (estimated_end_date, banner_duration_days) = event_end_date(
        prediction.global_date,
        duration,
        reset_end_adjustment(prediction.global_date, duration),
        confirmed_dates.confirmed_end_date(ConfirmedTimelineKind::Legend, &key),
    );
    let (boss_names, boss_card_ids, _) = legend_boss_metadata(event);

    BannerTimelineEvent {
        id: format!("legend-race-{}", event.index),
        event_type: BannerTimelineEventType::LegendRace,
        source: "legend",
        global_mission_event_id: None,
        gacha_id: None,
        gacha_ids: Vec::new(),
        gacha_type: None,
        gacha_type_name: None,
        card_type: None,
        year: None,
        image: event.image_url.clone().unwrap_or_default(),
        image_path: event.image_path.clone(),
        title: event.race_name.clone(),
        description: event.course.clone(),
        jp_release_date: event.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date,
        is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
        is_preliminary,
        banner_duration_days,
        tags: vec!["event", "legend-race"],
        pickup_card_ids: boss_card_ids,
        related_characters: boss_names,
        related_support_cards: Vec::new(),
        related_support_card_names: Vec::new(),
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn legend_boss_metadata(event: &TimelineLegendRace) -> (Vec<String>, Vec<i64>, Vec<String>) {
    let names = event.bosses.iter().map(|boss| boss.name.clone()).collect();
    let card_ids = event
        .bosses
        .iter()
        .filter_map(|boss| boss.card_id)
        .collect();
    let images = event
        .bosses
        .iter()
        .map(|boss| format!("assets/images/legend/boss/{}", boss.image))
        .collect();
    (names, card_ids, images)
}

fn legend_boss_card_id(image: &str) -> Option<i64> {
    image
        .rsplit(['/', '\\'])
        .next()?
        .split('.')
        .next()?
        .strip_prefix("chara_stand_")?
        .parse()
        .ok()
}

#[allow(non_snake_case)]
fn csvCampaignDates(
    event: &TimelineCampaign,
    confirmed_dates: &ConfirmedDateLookup,
) -> Option<(DateTime<Utc>, Option<DateTime<Utc>>)> {
    let image_lookup = image_key(&event.image);
    if !image_lookup.is_empty() {
        if let Some(date) = confirmed_dates.csv_campaigns.get(&image_lookup).copied() {
            return Some((
                date,
                confirmed_dates.csvEndDate(ConfirmedCsvKind::Campaign, &image_lookup),
            ));
        }
    }
    let id_key = event.campaign_id.to_string();
    confirmed_dates
        .csv_campaigns
        .get(&id_key)
        .copied()
        .map(|date| {
            (
                date,
                confirmed_dates.csvEndDate(ConfirmedCsvKind::Campaign, &id_key),
            )
        })
}

fn campaign_event(
    event: &TimelineCampaign,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    family_adjustments: &FamilyAdjustmentModels,
    observed_rate: f64,
) -> BannerTimelineEvent {
    let csv_override = csvCampaignDates(event, confirmed_dates);
    let official_global_dates = event
        .source_post_id
        .and_then(|post_id| confirmed_dates.global_news.get(&post_id));
    let (confirmed_global_date, confirmed_global_end) = match csv_override {
        Some((start, end)) => (Some(start), end),
        None => (
            official_global_dates
                .map(|dates| dates.start_at)
                .or(event.confirmed_global_start),
            official_global_dates
                .and_then(|dates| dates.end_at)
                .or(event.confirmed_global_end),
        ),
    };
    let prediction = apply_family_adjustment(
        calculate_global_date(
            event.start_at,
            confirmed_global_date,
            anchors,
            observed_rate,
        ),
        BannerTimelineEventType::Campaign,
        event.start_at,
        family_adjustments,
    );
    let duration = match (confirmed_global_date, confirmed_global_end) {
        (Some(start), Some(end)) => banner_duration_days(start, end),
        _ => banner_duration_days(event.start_at, event.end_at),
    }
    .max(1);
    let adjustment = reset_end_adjustment(prediction.global_date, duration);

    BannerTimelineEvent {
        id: format!("campaign-{}", event.campaign_id),
        event_type: BannerTimelineEventType::Campaign,
        source: "campaign",
        global_mission_event_id: event.global_mission_event_id,
        gacha_id: None,
        gacha_ids: Vec::new(),
        gacha_type: None,
        gacha_type_name: None,
        card_type: None,
        year: None,
        image: event
            .image_url
            .clone()
            .unwrap_or_else(|| event.image.clone()),
        image_path: event
            .image_path
            .clone()
            .or_else(|| Some(format!("assets/images/campaign/{}", event.image))),
        title: event
            .title
            .clone()
            .unwrap_or_else(|| "Limited-Time Missions".to_string()),
        description: event.description.clone(),
        jp_release_date: event.start_at,
        global_release_date: prediction.global_date,
        estimated_end_date: confirmed_global_end
            .unwrap_or_else(|| calculate_end_date(prediction.global_date, duration + adjustment)),
        is_confirmed: confirmed_global_date.is_some(),
        is_preliminary: false,
        banner_duration_days: duration,
        tags: vec!["mission campaign"],
        pickup_card_ids: Vec::new(),
        related_characters: Vec::new(),
        related_support_cards: Vec::new(),
        related_support_card_names: Vec::new(),
        gametora_url: None,
        umapyoi_url: None,
        prediction: prediction.into_info(),
        preliminary_changes: None,
    }
}

fn champions_description(event: &TimelineChampionsMeeting) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(track) = non_empty_string(&event.track) {
        parts.push(track);
    }
    if let Some(distance) = non_empty_string(&event.distance) {
        parts.push(distance);
    }
    if let Some(conditions) = non_empty_string(&event.conditions) {
        parts.push(conditions);
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("<br>"))
    }
}

fn non_empty_string(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn build_family_adjustment_models(
    story_events: &[TimelineStoryEvent],
    champions_meetings: &[TimelineChampionsMeeting],
    legend_races: &[TimelineLegendRace],
    campaigns: &[TimelineCampaign],
    news_events: &[NewsTimelineEvent],
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> FamilyAdjustmentModels {
    let mut samples = BTreeMap::<BannerTimelineEventType, Vec<FamilyAdjustmentSample>>::new();

    for event in story_events {
        if let Some(global) = confirmed_dates.story.get(&image_key(&event.image)).copied() {
            push_family_adjustment_sample(
                &mut samples,
                BannerTimelineEventType::StoryEvent,
                event.start_at,
                global,
                anchors,
                observed_rate,
            );
        }
    }

    for event in champions_meetings {
        if let Some(global) = confirmed_dates
            .champions
            .get(&champions_key(event.index))
            .copied()
        {
            push_family_adjustment_sample(
                &mut samples,
                BannerTimelineEventType::ChampionsMeeting,
                event.start_at,
                global,
                anchors,
                observed_rate,
            );
        }
    }

    for event in legend_races {
        if let Some(global) = confirmed_dates
            .legend
            .get(&legend_key(event.index))
            .copied()
        {
            push_family_adjustment_sample(
                &mut samples,
                BannerTimelineEventType::LegendRace,
                event.start_at,
                global,
                anchors,
                observed_rate,
            );
        }
    }

    for event in campaigns {
        if let Some(global) = csvCampaignDates(event, confirmed_dates)
            .map(|(date, _)| date)
            .or_else(|| {
                event
                    .source_post_id
                    .and_then(|post_id| confirmed_dates.global_news.get(&post_id))
                    .map(|dates| dates.start_at)
            })
            .or(event.confirmed_global_start)
        {
            push_family_adjustment_sample(
                &mut samples,
                BannerTimelineEventType::Campaign,
                event.start_at,
                global,
                anchors,
                observed_rate,
            );
        }
    }

    for event in news_events {
        if let Some(global) = confirmed_news_event_date(event, confirmed_dates) {
            let event_type = match event.kind {
                NewsTimelineKind::LeagueOfHeroes => BannerTimelineEventType::LeagueOfHeroes,
                NewsTimelineKind::ChampionsMeeting => BannerTimelineEventType::ChampionsMeeting,
                NewsTimelineKind::TrainingScenario => BannerTimelineEventType::ScenarioRelease,
                NewsTimelineKind::MastersChallenge => BannerTimelineEventType::MastersChallenge,
                NewsTimelineKind::TrainerSkillsTest => BannerTimelineEventType::TrainerSkillsTest,
                NewsTimelineKind::FactorResearch => BannerTimelineEventType::FactorResearch,
                NewsTimelineKind::StrongestTeam => BannerTimelineEventType::StrongestTeam,
                NewsTimelineKind::RacingCarnival => BannerTimelineEventType::RacingCarnival,
                NewsTimelineKind::UmaSanpo
                | NewsTimelineKind::HolidayCelebration
                | NewsTimelineKind::Campaign => BannerTimelineEventType::Campaign,
            };
            push_family_adjustment_sample(
                &mut samples,
                event_type,
                event.start_at,
                global,
                anchors,
                observed_rate,
            );
        }
    }

    FamilyAdjustmentModels {
        models: samples
            .into_iter()
            .map(|(event_type, mut samples)| {
                samples.sort_by_key(|sample| sample.jp);
                (event_type, FamilyAdjustmentModel { samples })
            })
            .collect(),
    }
}

fn push_family_adjustment_sample(
    samples: &mut BTreeMap<BannerTimelineEventType, Vec<FamilyAdjustmentSample>>,
    event_type: BannerTimelineEventType,
    jp_date: DateTime<Utc>,
    confirmed_global_date: DateTime<Utc>,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) {
    let baseline = calculate_global_date(jp_date, None, anchors, observed_rate).global_date;
    samples
        .entry(event_type)
        .or_default()
        .push(FamilyAdjustmentSample {
            jp: normalize_to_midnight_utc(jp_date),
            adjustment_days: days_between(baseline, confirmed_global_date),
        });
}

fn apply_family_adjustment(
    prediction: DatePrediction,
    event_type: BannerTimelineEventType,
    jp_date: DateTime<Utc>,
    family_adjustments: &FamilyAdjustmentModels,
) -> DatePrediction {
    if matches!(
        prediction.kind,
        PredictionKind::Confirmed | PredictionKind::Preliminary
    ) {
        return prediction;
    }

    let adjustment_days = family_adjustments.adjustment_days(event_type, jp_date);
    adjust_prediction(prediction, adjustment_days)
}

fn adjust_prediction(mut prediction: DatePrediction, adjustment_days: i64) -> DatePrediction {
    if adjustment_days == 0 {
        return prediction;
    }

    prediction.global_date += Duration::days(adjustment_days);
    prediction.schedule_adjustment_days =
        Some(prediction.schedule_adjustment_days.unwrap_or_default() + adjustment_days);
    prediction
}

impl FamilyAdjustmentModels {
    fn adjustment_days(&self, event_type: BannerTimelineEventType, jp_date: DateTime<Utc>) -> i64 {
        self.models
            .get(&event_type)
            .map(|model| model.adjustment_days(jp_date))
            .unwrap_or_default()
    }
}

impl FamilyAdjustmentModel {
    fn adjustment_days(&self, jp_date: DateTime<Utc>) -> i64 {
        if self.samples.is_empty() {
            return 0;
        }

        let jp_date = normalize_to_midnight_utc(jp_date);
        let before = self
            .samples
            .iter()
            .rev()
            .find(|sample| sample.jp <= jp_date);
        let after = self.samples.iter().find(|sample| sample.jp > jp_date);

        if let (Some(before), Some(after)) = (before, after) {
            let jp_range = days_between(before.jp, after.jp);
            if jp_range > 0 {
                let jp_progress = days_between(before.jp, jp_date);
                let adjustment = before.adjustment_days as f64
                    + (after.adjustment_days - before.adjustment_days) as f64 * jp_progress as f64
                        / jp_range as f64;
                return adjustment.round() as i64;
            }
        }

        let nearby_samples = if let Some(before) = before {
            self.samples
                .iter()
                .filter(|sample| sample.jp <= before.jp)
                .rev()
                .take(FAMILY_ADJUSTMENT_SAMPLE_LIMIT)
                .collect::<Vec<_>>()
        } else {
            self.samples
                .iter()
                .take(FAMILY_ADJUSTMENT_SAMPLE_LIMIT)
                .collect::<Vec<_>>()
        };

        weighted_adjustment(&nearby_samples, jp_date)
    }
}

fn weighted_adjustment(samples: &[&FamilyAdjustmentSample], jp_date: DateTime<Utc>) -> i64 {
    if samples.is_empty() {
        return 0;
    }

    let mut weighted_adjustment = 0.0;
    let mut total_weight = 0.0;
    for sample in samples {
        let distance = days_between(sample.jp, jp_date).abs() as f64;
        let weight = 1.0 / (distance + 1.0);
        weighted_adjustment += sample.adjustment_days as f64 * weight;
        total_weight += weight;
    }

    if total_weight == 0.0 {
        0
    } else {
        (weighted_adjustment / total_weight).round() as i64
    }
}

fn apply_closed_schedule_adjustment(
    events: &mut [BannerTimelineEvent],
    confirmed_dates: &ConfirmedDateLookup,
) {
    let Some(schedule_floor) = latest_closed_global_month(confirmed_dates)
        .map(|(year, month)| first_release_after_global_month(year, month))
    else {
        return;
    };

    let Some(latest_confirmed_event) = events
        .iter()
        .filter(|event| {
            event.is_confirmed
                && matches!(
                    event.event_type,
                    BannerTimelineEventType::CharacterBanner
                        | BannerTimelineEventType::SupportCardBanner
                )
        })
        .max_by_key(|event| (event.global_release_date, event.jp_release_date))
    else {
        return;
    };

    let latest_confirmed_jp = normalize_to_midnight_utc(latest_confirmed_event.jp_release_date);
    let first_unconfirmed = events
        .iter()
        .filter(|event| {
            !event.hasKnownGlobalDate()
                && matches!(
                    event.event_type,
                    BannerTimelineEventType::CharacterBanner
                        | BannerTimelineEventType::SupportCardBanner
                )
                && normalize_to_midnight_utc(event.jp_release_date) >= latest_confirmed_jp
                && event.global_release_date < schedule_floor
        })
        .min_by_key(|event| (event.global_release_date, event.jp_release_date));

    let Some(first_unconfirmed) = first_unconfirmed else {
        return;
    };

    let first_unconfirmed_jp = normalize_to_midnight_utc(first_unconfirmed.jp_release_date);
    let shift = schedule_floor - first_unconfirmed.global_release_date;
    if shift <= Duration::zero() {
        return;
    }

    let adjustment_days = shift.num_days();
    for event in events.iter_mut().filter(|event| {
        !event.hasKnownGlobalDate()
            && normalize_to_midnight_utc(event.jp_release_date) >= first_unconfirmed_jp
    }) {
        event.global_release_date += shift;
        event.estimated_end_date += shift;
        event.prediction.schedule_adjustment_days = Some(
            event
                .prediction
                .schedule_adjustment_days
                .unwrap_or_default()
                + adjustment_days,
        );
    }
}

fn apply_grouped_event_adjustment(events: &mut [BannerTimelineEvent]) {
    let patterns = grouped_event_patterns(events);
    if patterns.is_empty() {
        return;
    }

    let character_events = events
        .iter()
        .filter(|event| event.event_type == BannerTimelineEventType::CharacterBanner)
        .map(|event| {
            (
                normalize_to_midnight_utc(event.jp_release_date),
                event.global_release_date,
            )
        })
        .collect::<Vec<_>>();

    for event in events
        .iter_mut()
        .filter(|event| !event.hasKnownGlobalDate() && is_groupable_event_type(event.event_type))
    {
        let event_jp = normalize_to_midnight_utc(event.jp_release_date);
        let Some((character_jp, character_global)) =
            nearest_character_release(event_jp, &character_events)
        else {
            continue;
        };

        let jp_offset = days_between(character_jp, event_jp);
        let Some(global_offset) = patterns.get(&(event.event_type, jp_offset)).copied() else {
            continue;
        };

        let grouped_global = character_global + Duration::days(global_offset);
        let shift = grouped_global - event.global_release_date;
        if shift == Duration::zero() {
            continue;
        }

        event.global_release_date += shift;
        event.estimated_end_date += shift;
        event.prediction.schedule_adjustment_days = Some(
            event
                .prediction
                .schedule_adjustment_days
                .unwrap_or_default()
                + shift.num_days(),
        );
    }
}

fn align_paid_banners_with_releases(events: &mut [BannerTimelineEvent], observed_rate: f64) {
    let primary_dates = events
        .iter()
        .filter(|event| {
            event.hasKnownGlobalDate()
                && matches!(
                    event.event_type,
                    BannerTimelineEventType::CharacterBanner
                        | BannerTimelineEventType::SupportCardBanner
                )
        })
        .fold(
            BTreeMap::<DateTime<Utc>, DateTime<Utc>>::new(),
            |mut dates, event| {
                let jp_date = normalize_to_midnight_utc(event.jp_release_date);
                dates
                    .entry(jp_date)
                    .and_modify(|global_date| {
                        *global_date = (*global_date).max(event.global_release_date)
                    })
                    .or_insert(event.global_release_date);
                dates
            },
        );

    // Only confirmed normal releases anchor paid predictions. Projected normal
    // releases below are availability floors for included cards, not anchors.
    let anchors = monotonic_schedule_anchors(
        &primary_dates
            .iter()
            .map(|(jp, global)| CalibrationAnchor {
                jp: *jp,
                global: *global,
            })
            .collect::<Vec<_>>(),
    );

    let mut first_releases = BTreeMap::new();
    for event in events.iter().filter(|event| {
        matches!(
            event.event_type,
            BannerTimelineEventType::CharacterBanner | BannerTimelineEventType::SupportCardBanner
        )
    }) {
        for card_id in &event.pickup_card_ids {
            first_releases
                .entry((event.event_type, *card_id))
                .and_modify(|date: &mut DateTime<Utc>| {
                    *date = (*date).min(event.global_release_date)
                })
                .or_insert(event.global_release_date);
        }
    }
    // Split paid pools released together must all wait for their latest pickup.
    let mut pickup_floors = BTreeMap::new();
    for event in events.iter().filter(|event| {
        event.event_type == BannerTimelineEventType::PaidBanner && !event.hasKnownGlobalDate()
    }) {
        let kind = match event.card_type.as_deref() {
            Some("character") => BannerTimelineEventType::CharacterBanner,
            Some("support") => BannerTimelineEventType::SupportCardBanner,
            _ => continue,
        };
        if let Some(latest_pickup) = event
            .pickup_card_ids
            .iter()
            .filter_map(|id| first_releases.get(&(kind, *id)))
            .max()
            .copied()
        {
            pickup_floors
                .entry(normalize_to_midnight_utc(event.jp_release_date))
                .and_modify(|date: &mut DateTime<Utc>| *date = (*date).max(latest_pickup))
                .or_insert(latest_pickup);
        }
    }

    for event in events.iter_mut().filter(|event| {
        event.event_type == BannerTimelineEventType::PaidBanner && !event.hasKnownGlobalDate()
    }) {
        let jp_date = normalize_to_midnight_utc(event.jp_release_date);
        let scheduled_date = primary_dates.get(&jp_date).copied().unwrap_or_else(|| {
            calculate_global_date(jp_date, None, &anchors, observed_rate).global_date
        });
        let paid_date = pickup_floors
            .get(&jp_date)
            .copied()
            .map_or(scheduled_date, |floor| scheduled_date.max(floor));

        let shift = paid_date - event.global_release_date;
        if shift == Duration::zero() {
            continue;
        }
        event.global_release_date += shift;
        event.estimated_end_date += shift;
        event.prediction.schedule_adjustment_days = Some(
            event
                .prediction
                .schedule_adjustment_days
                .unwrap_or_default()
                + shift.num_days(),
        );
    }
}

fn grouped_event_patterns(
    events: &[BannerTimelineEvent],
) -> BTreeMap<(BannerTimelineEventType, i64), i64> {
    let confirmed_character_events = events
        .iter()
        .filter(|event| {
            event.event_type == BannerTimelineEventType::CharacterBanner && event.is_confirmed
        })
        .map(|event| {
            (
                normalize_to_midnight_utc(event.jp_release_date),
                event.global_release_date,
            )
        })
        .collect::<Vec<_>>();

    let mut samples = BTreeMap::<(BannerTimelineEventType, i64, i64), usize>::new();
    for event in events
        .iter()
        .filter(|event| event.is_confirmed && is_groupable_event_type(event.event_type))
    {
        let event_jp = normalize_to_midnight_utc(event.jp_release_date);
        let Some((character_jp, character_global)) =
            nearest_character_release(event_jp, &confirmed_character_events)
        else {
            continue;
        };
        let jp_offset = days_between(character_jp, event_jp);
        let global_offset = days_between(character_global, event.global_release_date);
        *samples
            .entry((event.event_type, jp_offset, global_offset))
            .or_default() += 1;
    }

    let mut best = BTreeMap::<(BannerTimelineEventType, i64), (i64, usize)>::new();
    for ((event_type, jp_offset, global_offset), count) in samples {
        best.entry((event_type, jp_offset))
            .and_modify(|(best_offset, best_count)| {
                if count > *best_count {
                    *best_offset = global_offset;
                    *best_count = count;
                }
            })
            .or_insert((global_offset, count));
    }

    best.into_iter()
        .map(|(key, (global_offset, _))| (key, global_offset))
        .collect()
}

fn nearest_character_release(
    event_jp: DateTime<Utc>,
    character_events: &[(DateTime<Utc>, DateTime<Utc>)],
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    character_events
        .iter()
        .filter_map(|(character_jp, character_global)| {
            let offset = days_between(*character_jp, event_jp);
            if offset.abs() <= GROUPING_JP_WINDOW_DAYS {
                Some((offset.abs(), *character_jp, *character_global))
            } else {
                None
            }
        })
        .min_by_key(|(distance, character_jp, _)| (*distance, *character_jp))
        .map(|(_, character_jp, character_global)| (character_jp, character_global))
}

fn is_groupable_event_type(event_type: BannerTimelineEventType) -> bool {
    matches!(
        event_type,
        BannerTimelineEventType::StoryEvent
            | BannerTimelineEventType::ChampionsMeeting
            | BannerTimelineEventType::LegendRace
            | BannerTimelineEventType::Campaign
            | BannerTimelineEventType::ScenarioRelease
    )
}

fn annotate_calendar_likelihoods(
    events: &mut [BannerTimelineEvent],
    model: &CalendarLikelihoodModel,
) {
    let character_gap_by_id = character_neighbor_gaps(events);
    let character_counts_by_month = events
        .iter()
        .filter(|event| event.event_type == BannerTimelineEventType::CharacterBanner)
        .fold(BTreeMap::<(i32, u32), usize>::new(), |mut counts, event| {
            let key = (
                event.global_release_date.year(),
                event.global_release_date.month(),
            );
            *counts.entry(key).or_default() += 1;
            counts
        });

    for event in events.iter_mut().filter(|event| !event.is_confirmed) {
        let month_key = (
            event.global_release_date.year(),
            event.global_release_date.month(),
        );
        let month_count = character_counts_by_month
            .get(&month_key)
            .copied()
            .unwrap_or_default();
        let weekday = event.global_release_date.weekday().num_days_from_monday();
        let day_of_month = event.global_release_date.day();
        let month_probability = model.month_count_probability(month_count);
        let weekday_probability = model.weekday_probability(event.event_type, weekday);
        let day_probability = model.month_day_probability(event.event_type, day_of_month);
        let (previous_gap_days, next_gap_days) = character_gap_by_id
            .get(&event.id)
            .copied()
            .unwrap_or((None, None));
        let previous_gap_probability =
            previous_gap_days.map(|gap| model.character_gap_probability(gap));
        let next_gap_probability = next_gap_days.map(|gap| model.character_gap_probability(gap));
        let mut score_factors = vec![month_probability, weekday_probability, day_probability];
        if let Some(probability) = previous_gap_probability {
            score_factors.push(probability);
        }
        if let Some(probability) = next_gap_probability {
            score_factors.push(probability);
        }
        let score = geometric_mean(&score_factors);

        event.prediction.calendar_likelihood = Some(CalendarLikelihood {
            month_character_banner_count: month_count,
            month_character_banner_count_probability: round_probability(month_probability),
            weekday: weekday_name(weekday).to_string(),
            weekday_probability: round_probability(weekday_probability),
            day_of_month,
            day_of_month_probability: round_probability(day_probability),
            previous_character_gap_days: previous_gap_days,
            previous_character_gap_probability: previous_gap_probability.map(round_probability),
            next_character_gap_days: next_gap_days,
            next_character_gap_probability: next_gap_probability.map(round_probability),
            score: round_probability(score),
        });
    }
}

fn character_neighbor_gaps(
    events: &[BannerTimelineEvent],
) -> BTreeMap<String, (Option<i64>, Option<i64>)> {
    let mut character_events = events
        .iter()
        .filter(|event| event.event_type == BannerTimelineEventType::CharacterBanner)
        .collect::<Vec<_>>();
    character_events.sort_by_key(|event| (event.global_release_date, event.jp_release_date));

    let mut gaps = BTreeMap::new();
    for (index, event) in character_events.iter().enumerate() {
        let previous_gap = index.checked_sub(1).map(|previous_index| {
            days_between(
                character_events[previous_index].global_release_date,
                event.global_release_date,
            )
        });
        let next_gap = character_events.get(index + 1).map(|next_event| {
            days_between(event.global_release_date, next_event.global_release_date)
        });
        gaps.insert(event.id.clone(), (previous_gap, next_gap));
    }

    gaps
}

impl CalendarLikelihoodModel {
    fn from_events(events: &[BannerTimelineEvent]) -> Self {
        let confirmed_character_dates = events
            .iter()
            .filter(|event| {
                event.event_type == BannerTimelineEventType::CharacterBanner && event.is_confirmed
            })
            .map(|event| event.global_release_date)
            .collect::<Vec<_>>();

        let mut character_counts_by_month = BTreeMap::<(i32, u32), usize>::new();
        let mut character_gap_counts = BTreeMap::<usize, usize>::new();
        let mut weekday_counts = BTreeMap::<u32, usize>::new();
        let mut month_day_counts = BTreeMap::<u32, usize>::new();
        let mut event_type_weekday_counts =
            BTreeMap::<BannerTimelineEventType, BTreeMap<u32, usize>>::new();
        let mut event_type_month_day_counts =
            BTreeMap::<BannerTimelineEventType, BTreeMap<u32, usize>>::new();
        let mut event_type_totals = BTreeMap::<BannerTimelineEventType, usize>::new();

        for event in events.iter().filter(|event| event.is_confirmed) {
            let weekday = event.global_release_date.weekday().num_days_from_monday();
            let day = event.global_release_date.day();
            *event_type_totals.entry(event.event_type).or_default() += 1;
            *event_type_weekday_counts
                .entry(event.event_type)
                .or_default()
                .entry(weekday)
                .or_default() += 1;
            *event_type_month_day_counts
                .entry(event.event_type)
                .or_default()
                .entry(day)
                .or_default() += 1;
        }

        for date in &confirmed_character_dates {
            if !is_global_launch_month(*date) {
                *character_counts_by_month
                    .entry((date.year(), date.month()))
                    .or_default() += 1;
            }
            *weekday_counts
                .entry(date.weekday().num_days_from_monday())
                .or_default() += 1;
            *month_day_counts.entry(date.day()).or_default() += 1;
        }

        let mut sorted_confirmed_dates = confirmed_character_dates.clone();
        sorted_confirmed_dates.sort();
        for window in sorted_confirmed_dates.windows(2) {
            if window.iter().any(|date| is_global_launch_month(*date)) {
                continue;
            }
            let gap = days_between(window[0], window[1]);
            if gap >= 0 {
                *character_gap_counts.entry(gap as usize).or_default() += 1;
            }
        }

        let month_count_frequency = character_counts_by_month.values().fold(
            BTreeMap::<usize, usize>::new(),
            |mut frequency, count| {
                *frequency.entry(*count).or_default() += 1;
                frequency
            },
        );

        let month_total = character_counts_by_month.len();
        let character_gap_total = character_gap_counts.values().sum::<usize>();
        let weekday_total = confirmed_character_dates.len();
        let month_day_total = confirmed_character_dates.len();

        let month_count_probabilities = probability_map(&month_count_frequency, month_total);
        let character_gap_probabilities =
            probability_map(&character_gap_counts, character_gap_total);
        let weekday_probabilities = probability_map(&weekday_counts, weekday_total);
        let month_day_probabilities = probability_map(&month_day_counts, month_day_total);
        let event_type_likelihoods = event_type_calendar_likelihoods(
            &event_type_weekday_counts,
            &event_type_month_day_counts,
            &event_type_totals,
        );
        let mut event_type_weekday_probabilities = BTreeMap::new();
        let mut event_type_month_day_probabilities = BTreeMap::new();
        let mut default_event_type_weekday_probabilities = BTreeMap::new();
        let mut default_event_type_month_day_probabilities = BTreeMap::new();

        for event_type in timeline_event_types() {
            let total = event_type_totals
                .get(&event_type)
                .copied()
                .unwrap_or_default();
            if let Some(counts) = event_type_weekday_counts.get(&event_type) {
                event_type_weekday_probabilities.insert(event_type, probability_map(counts, total));
            }
            if let Some(counts) = event_type_month_day_counts.get(&event_type) {
                event_type_month_day_probabilities
                    .insert(event_type, probability_map(counts, total));
            }
            default_event_type_weekday_probabilities
                .insert(event_type, default_probability(total, 7));
            default_event_type_month_day_probabilities
                .insert(event_type, default_probability(total, 31));
        }

        CalendarLikelihoodModel {
            month_count_likelihoods: count_likelihoods(&month_count_frequency, month_total),
            character_gap_likelihoods: count_likelihoods(
                &character_gap_counts,
                character_gap_total,
            ),
            weekday_likelihoods: weekday_likelihoods(&weekday_counts, weekday_total),
            month_day_likelihoods: month_day_likelihoods(&month_day_counts, month_day_total),
            event_type_likelihoods,
            default_month_count_probability: default_probability(
                month_total,
                month_count_frequency.len(),
            ),
            default_character_gap_probability: default_probability(
                character_gap_total,
                character_gap_counts.len(),
            ),
            default_weekday_probability: default_probability(weekday_total, 7),
            default_month_day_probability: default_probability(month_day_total, 31),
            month_count_probabilities,
            character_gap_probabilities,
            weekday_probabilities,
            month_day_probabilities,
            event_type_weekday_probabilities,
            event_type_month_day_probabilities,
            default_event_type_weekday_probabilities,
            default_event_type_month_day_probabilities,
        }
    }

    fn month_count_probability(&self, count: usize) -> f64 {
        self.month_count_probabilities
            .get(&count)
            .copied()
            .unwrap_or(self.default_month_count_probability)
    }

    fn character_gap_probability(&self, gap_days: i64) -> f64 {
        usize::try_from(gap_days)
            .ok()
            .and_then(|gap| self.character_gap_probabilities.get(&gap).copied())
            .unwrap_or(self.default_character_gap_probability)
    }

    fn weekday_probability(&self, event_type: BannerTimelineEventType, weekday: u32) -> f64 {
        match self.event_type_weekday_probabilities.get(&event_type) {
            Some(probabilities) if !probabilities.is_empty() => {
                probabilities.get(&weekday).copied().unwrap_or_else(|| {
                    self.default_event_type_weekday_probabilities
                        .get(&event_type)
                        .copied()
                        .unwrap_or(self.default_weekday_probability)
                })
            }
            _ => self
                .weekday_probabilities
                .get(&weekday)
                .copied()
                .unwrap_or(self.default_weekday_probability),
        }
    }

    fn month_day_probability(&self, event_type: BannerTimelineEventType, day: u32) -> f64 {
        match self.event_type_month_day_probabilities.get(&event_type) {
            Some(probabilities) if !probabilities.is_empty() => {
                probabilities.get(&day).copied().unwrap_or_else(|| {
                    self.default_event_type_month_day_probabilities
                        .get(&event_type)
                        .copied()
                        .unwrap_or(self.default_month_day_probability)
                })
            }
            _ => self
                .month_day_probabilities
                .get(&day)
                .copied()
                .unwrap_or(self.default_month_day_probability),
        }
    }
}

fn event_type_calendar_likelihoods(
    weekday_counts: &BTreeMap<BannerTimelineEventType, BTreeMap<u32, usize>>,
    month_day_counts: &BTreeMap<BannerTimelineEventType, BTreeMap<u32, usize>>,
    totals: &BTreeMap<BannerTimelineEventType, usize>,
) -> Vec<EventTypeCalendarLikelihood> {
    timeline_event_types()
        .iter()
        .copied()
        .map(|event_type| {
            let samples = totals.get(&event_type).copied().unwrap_or_default();
            let weekday_likelihoods = weekday_counts
                .get(&event_type)
                .map(|counts| weekday_likelihoods(counts, samples))
                .unwrap_or_default();
            let month_day_likelihoods = month_day_counts
                .get(&event_type)
                .map(|counts| month_day_likelihoods(counts, samples))
                .unwrap_or_default();

            EventTypeCalendarLikelihood {
                event_type,
                samples,
                weekday_likelihoods,
                month_day_likelihoods,
            }
        })
        .collect()
}

fn probability_map<K>(counts: &BTreeMap<K, usize>, total: usize) -> BTreeMap<K, f64>
where
    K: Copy + Ord,
{
    if total == 0 {
        return BTreeMap::new();
    }

    counts
        .iter()
        .map(|(value, samples)| (*value, *samples as f64 / total as f64))
        .collect()
}

fn geometric_mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }

    values
        .iter()
        .product::<f64>()
        .powf(1.0 / values.len() as f64)
}

fn count_likelihoods(counts: &BTreeMap<usize, usize>, total: usize) -> Vec<CountLikelihood> {
    counts
        .iter()
        .map(|(value, samples)| CountLikelihood {
            value: *value,
            samples: *samples,
            probability: probability(*samples, total),
        })
        .collect()
}

fn weekday_likelihoods(counts: &BTreeMap<u32, usize>, total: usize) -> Vec<NamedLikelihood> {
    (0..7)
        .filter_map(|weekday| {
            counts.get(&weekday).map(|samples| NamedLikelihood {
                value: weekday_name(weekday).to_string(),
                samples: *samples,
                probability: probability(*samples, total),
            })
        })
        .collect()
}

fn month_day_likelihoods(counts: &BTreeMap<u32, usize>, total: usize) -> Vec<CountLikelihood> {
    counts
        .iter()
        .map(|(value, samples)| CountLikelihood {
            value: *value as usize,
            samples: *samples,
            probability: probability(*samples, total),
        })
        .collect()
}

fn probability(samples: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        round_probability(samples as f64 / total as f64)
    }
}

fn default_probability(total: usize, observed_buckets: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        1.0 / (total + observed_buckets + 1) as f64
    }
}

fn round_probability(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn weekday_name(weekday: u32) -> &'static str {
    match weekday {
        0 => "monday",
        1 => "tuesday",
        2 => "wednesday",
        3 => "thursday",
        4 => "friday",
        5 => "saturday",
        6 => "sunday",
        _ => "unknown",
    }
}

fn is_global_launch_month(date: DateTime<Utc>) -> bool {
    date.year() == GLOBAL_LAUNCH_YEAR && date.month() == GLOBAL_LAUNCH_MONTH
}

fn build_banner_confirmed_anchors(
    character_banners: &[TimelineCharacterBanner],
    support_banners: &[TimelineSupportBanner],
    confirmed_dates: &ConfirmedDateLookup,
) -> Vec<CalibrationAnchor> {
    let mut anchors = Vec::new();

    for banner in character_banners {
        if confirmed_dates
            .preliminary_characters
            .contains(&banner.gacha_id)
        {
            continue;
        }
        if let Some(global) = confirmed_dates.character.get(&banner.gacha_id).copied() {
            anchors.push(CalibrationAnchor {
                jp: normalize_to_midnight_utc(banner.start_at),
                global,
            });
        }
    }

    for banner in support_banners {
        if confirmed_dates
            .preliminary_supports
            .contains(&banner.gacha_id)
        {
            continue;
        }
        if let Some(global) = confirmed_dates.support.get(&banner.gacha_id).copied() {
            anchors.push(CalibrationAnchor {
                jp: normalize_to_midnight_utc(banner.start_at),
                global,
            });
        }
    }

    anchors
}

fn build_anniversary_schedule_anchors(
    base_anchors: &[CalibrationAnchor],
    confirmed_dates: &ConfirmedDateLookup,
) -> Vec<CalibrationAnchor> {
    let mut anchors = base_anchors.to_vec();

    for (&index, &global) in &confirmed_dates.anniversary {
        if confirmed_dates.preliminary_anniversary.contains(&index) {
            continue;
        }
        anchors.push(CalibrationAnchor {
            jp: projected_jp_anniversary_date(index),
            global,
        });
    }

    monotonic_schedule_anchors(&anchors)
}

/// The Global dates of the anniversaries whose campaign the Global master holds. An anniversary
/// starts with the earliest mission campaign named for an anniversary that JP began in the
/// `ANNIVERSARY_CAMPAIGN_WINDOW_DAYS` up to the anniversary's JP date, so it starts on Global
/// when the Global master starts that campaign.
#[allow(non_snake_case)]
fn anniversaryDates(
    connection: &Connection,
    campaigns: &[TimelineCampaign],
) -> Result<BTreeMap<u32, DateTime<Utc>>> {
    let global = masterSchedule(
        connection,
        &["campaign_data"],
        "SELECT campaign_id, MIN(start_time), MAX(end_time) FROM campaign_data
         GROUP BY campaign_id HAVING MIN(start_time) >= ?1",
        global_launch_date().timestamp(),
    )?;
    let anniversary_campaigns = campaigns
        .iter()
        .filter(|campaign| {
            campaign
                .title
                .as_deref()
                .is_some_and(|title| title.to_ascii_lowercase().contains("anniversary"))
        })
        .collect::<Vec<_>>();

    let mut dates = BTreeMap::new();
    for index in 1.. {
        let jp_date = projected_jp_anniversary_date(index).date_naive();
        let days_before =
            |campaign: &TimelineCampaign| (jp_date - campaign.start_at.date_naive()).num_days();
        // Every later anniversary comes after the last campaign as well.
        if anniversary_campaigns
            .iter()
            .all(|campaign| days_before(campaign) >= ANNIVERSARY_CAMPAIGN_WINDOW_DAYS)
        {
            break;
        }

        let first = anniversary_campaigns
            .iter()
            .filter(|campaign| {
                (0..ANNIVERSARY_CAMPAIGN_WINDOW_DAYS).contains(&days_before(campaign))
            })
            .min_by_key(|campaign| campaign.start_at);
        if let Some(&(start, _)) = first.and_then(|campaign| global.get(&campaign.campaign_id)) {
            dates.insert(index, start);
        }
    }
    Ok(dates)
}

/// The dates the Global master gives Champions Meetings, story events, Legend Races and Uma Sanpo
/// campaigns the timeline lists from JP data. The JP master ties the two together: a Global
/// schedule keeps its JP id, and the JP schedule under that id runs when the JP event did.
#[allow(non_snake_case)]
fn globalMasterConfirmations(
    connection: &Connection,
    jp_master: &Connection,
    champions_meetings: &[TimelineChampionsMeeting],
    story_events: &[TimelineStoryEvent],
    legend_races: &[TimelineLegendRace],
    news_events: &[NewsTimelineEvent],
) -> Result<Vec<ConfirmedTimelineDate>> {
    let since = global_launch_date().timestamp();
    let schedules = |tables: &[&str], sql: &str| -> Result<_> {
        Ok((
            masterSchedule(connection, tables, sql, since)?,
            masterSchedule(jp_master, tables, sql, 0)?,
        ))
    };
    let confirmed = |kind, key, (start, end)| ConfirmedTimelineDate {
        kind,
        key,
        global_date: start,
        global_end_date: end,
    };
    let mut dates = Vec::new();

    let (global, jp) = schedules(
        &["champions_schedule"],
        "SELECT id, MIN(start_date), MAX(end_date) FROM champions_schedule
         GROUP BY id HAVING MIN(start_date) >= ?1",
    )?;
    for (id, &schedule) in &global {
        let Some(&(jp_start, jp_end)) = jp.get(id) else {
            continue;
        };
        // The timeline dates a meeting by its race start, inside the schedule's window.
        let Some(meeting) = champions_meetings
            .iter()
            .find(|meeting| meeting.start_at >= jp_start && meeting.start_at < jp_end)
        else {
            continue;
        };
        dates.push(confirmed(
            ConfirmedTimelineKind::Champions,
            champions_key(meeting.index),
            schedule,
        ));
    }

    let (global, jp) = schedules(
        &["story_event_data"],
        "SELECT story_event_id, MIN(start_date), MAX(ending_date) FROM story_event_data
         GROUP BY story_event_id HAVING MIN(start_date) >= ?1",
    )?;
    for (id, &schedule) in &global {
        let Some(&(jp_start, _)) = jp.get(id) else {
            continue;
        };
        // Events the JP master lists itself are not confirmed by the Global one.
        let Some(event) = story_events.iter().find(|event| {
            event.master_event_id.is_none() && event.start_at.date_naive() == jp_start.date_naive()
        }) else {
            continue;
        };
        dates.push(confirmed(
            ConfirmedTimelineKind::Story,
            image_key(&event.image),
            schedule,
        ));
    }

    // A Legend Race runs one group after another; the race spans every group it holds.
    let (global, jp) = schedules(
        &["legend_race"],
        "SELECT group_id, MIN(start_date), MAX(end_date) FROM legend_race
         GROUP BY group_id HAVING MIN(start_date) >= ?1",
    )?;
    for race in legend_races {
        let span = global
            .iter()
            .filter(|(id, _)| {
                jp.get(id).is_some_and(|&(jp_start, _)| {
                    jp_start >= race.start_at && jp_start <= race.end_at
                })
            })
            .map(|(_, &schedule)| schedule)
            .reduce(|(start, end), (group_start, group_end)| {
                (start.min(group_start), end.max(group_end))
            });
        let Some(span) = span else {
            continue;
        };
        dates.push(confirmed(
            ConfirmedTimelineKind::Legend,
            legend_key(race.index),
            span,
        ));
    }

    let (global, jp) = schedules(
        &["campaign_walking_data", "campaign_data"],
        "SELECT walking.campaign_id, MIN(campaign.start_time), MAX(campaign.end_time)
         FROM campaign_walking_data walking
         JOIN campaign_data campaign ON campaign.campaign_id = walking.campaign_id
         GROUP BY walking.campaign_id HAVING MIN(campaign.start_time) >= ?1",
    )?;
    for (id, &schedule) in &global {
        let Some(&(jp_start, _)) = jp.get(id) else {
            continue;
        };
        let Some(event) = news_events.iter().find(|event| {
            event.kind == NewsTimelineKind::UmaSanpo
                && event.start_at.date_naive() == jp_start.date_naive()
        }) else {
            continue;
        };
        dates.push(confirmed(
            ConfirmedTimelineKind::Campaign,
            image_key(&event.key),
            schedule,
        ));
    }

    Ok(dates)
}

/// The start and end of each schedule `sql` selects by id, counting those that start at `since`
/// or later. Empty when the master lacks one of `tables`.
#[allow(non_snake_case)]
fn masterSchedule(
    connection: &Connection,
    tables: &[&str],
    sql: &str,
    since: i64,
) -> Result<BTreeMap<i64, (DateTime<Utc>, DateTime<Utc>)>> {
    for table in tables {
        if !timeline_table_exists(connection, table)? {
            return Ok(BTreeMap::new());
        }
    }

    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([since], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut schedule = BTreeMap::new();
    for row in rows {
        let (id, start, end) = row?;
        // Masters end a schedule on the second before the reset, so the end is the reset itself.
        let end = master_timestamp(end)? + Duration::seconds(1);
        schedule.insert(id, (master_timestamp(start)?, end));
    }
    Ok(schedule)
}

/// Confirmations in order of precedence: the Global master's gachas, then its other schedules
/// (`master_dates`), then what they let us infer, the banners Global skipped.
fn build_confirmed_date_lookup(
    character_banners: &[CharacterBanner],
    support_banners: &[SupportBanner],
    paid_banners: &[PaidBanner],
    timeline_character_banners: &[TimelineCharacterBanner],
    timeline_support_banners: &[TimelineSupportBanner],
    timeline_paid_banners: &[TimelinePaidBanner],
    additional_gacha_banners: &[AdditionalGachaBanner],
    master_dates: Vec<ConfirmedTimelineDate>,
) -> Result<ConfirmedDateLookup> {
    let mut lookup = ConfirmedDateLookup {
        character: BTreeMap::new(),
        support: BTreeMap::new(),
        paid: BTreeMap::new(),
        story: BTreeMap::new(),
        champions: BTreeMap::new(),
        legend: BTreeMap::new(),
        campaign: BTreeMap::new(),
        csv_campaigns: BTreeMap::new(),
        news_events: BTreeMap::new(),
        global_news: crate::generators::planner::load_global_news_timeline_metadata()?,
        anniversary: BTreeMap::new(),
        skipped_characters: BTreeSet::new(),
        skipped_supports: BTreeSet::new(),
        absorbed_characters: BTreeSet::new(),
        absorbed_supports: BTreeSet::new(),
        merged_character_gachas: BTreeMap::new(),
        merged_support_gachas: BTreeMap::new(),
        character_end_dates: BTreeMap::new(),
        support_end_dates: BTreeMap::new(),
        paid_end_dates: BTreeMap::new(),
        preliminary_characters: BTreeSet::new(),
        preliminary_supports: BTreeSet::new(),
        preliminary_paid: BTreeSet::new(),
        preliminary_story: BTreeSet::new(),
        preliminary_champions: BTreeSet::new(),
        preliminary_legend: BTreeSet::new(),
        preliminary_campaign: BTreeSet::new(),
        preliminary_anniversary: BTreeSet::new(),
        end_dates: BTreeMap::new(),
        csv_end_dates: BTreeMap::new(),
        hidden: BTreeSet::new(),
    };

    for banner in character_banners {
        if timeline_character_banners
            .iter()
            .any(|timeline_banner| character_banner_matches_timeline(banner, timeline_banner))
            || additional_gacha_banners.iter().any(|additional| {
                additional.kind == AdditionalGachaKind::Character
                    && additional.gacha_id == banner.gacha_id
                    && matching_pickup_candidates(
                        &banner.pickup_card_ids,
                        &additional.pickup_card_ids,
                    )
            })
        {
            lookup.character.insert(banner.gacha_id, banner.start_at);
        }
    }
    for banner in support_banners {
        if timeline_support_banners
            .iter()
            .any(|timeline_banner| support_banner_matches_timeline(banner, timeline_banner))
            || additional_gacha_banners.iter().any(|additional| {
                additional.kind == AdditionalGachaKind::Support
                    && additional.gacha_id == banner.gacha_id
                    && matching_pickup_candidates(
                        &banner.pickup_card_ids,
                        &additional.pickup_card_ids,
                    )
            })
        {
            lookup.support.insert(banner.gacha_id, banner.start_at);
        }
    }
    for banner in paid_banners {
        if timeline_paid_banners
            .iter()
            .any(|timeline_banner| paid_banner_matches_timeline(banner, timeline_banner))
        {
            lookup.paid.insert(banner.gacha_id, banner.start_at);
        }
    }

    for date in master_dates {
        let confirmed = match date.kind {
            ConfirmedTimelineKind::Story => &mut lookup.story,
            ConfirmedTimelineKind::Champions => &mut lookup.champions,
            ConfirmedTimelineKind::Legend => &mut lookup.legend,
            ConfirmedTimelineKind::Campaign => &mut lookup.campaign,
        };
        confirmed.insert(date.key.clone(), date.global_date);
        lookup
            .end_dates
            .insert((date.kind, date.key), date.global_end_date);
    }

    let additional = |kind| {
        additional_gacha_banners
            .iter()
            .filter(move |banner| banner.kind == kind)
            .map(|banner| (banner.gacha_id, banner.start_at))
    };
    let characters = timeline_character_banners
        .iter()
        .map(|banner| (banner.gacha_id, banner.start_at))
        .chain(additional(AdditionalGachaKind::Character))
        .collect::<Vec<_>>();
    let supports = timeline_support_banners
        .iter()
        .map(|banner| (banner.gacha_id, banner.start_at))
        .chain(additional(AdditionalGachaKind::Support))
        .collect::<Vec<_>>();
    lookup.skipped_characters = skippedBanners(&characters, &lookup.character);
    lookup.skipped_supports = skippedBanners(&supports, &lookup.support);

    Ok(lookup)
}

/// The banners Global skipped, from their gacha ids and JP releases: those without a Global date
/// although Global confirmed a banner of their kind that JP released at least
/// `SKIPPED_BANNER_MARGIN_DAYS` later. The margin keeps a banner Global swapped with a close
/// neighbour on the timeline until Global confirms it too.
#[allow(non_snake_case)]
fn skippedBanners(
    releases: &[(i64, DateTime<Utc>)],
    confirmed: &BTreeMap<i64, DateTime<Utc>>,
) -> BTreeSet<i64> {
    let Some(latest_confirmed) = releases
        .iter()
        .filter(|(gacha_id, _)| confirmed.contains_key(gacha_id))
        .map(|(_, jp_start)| jp_start.date_naive())
        .max()
    else {
        return BTreeSet::new();
    };

    releases
        .iter()
        .filter(|(gacha_id, jp_start)| {
            !confirmed.contains_key(gacha_id)
                && (latest_confirmed - jp_start.date_naive()).num_days()
                    >= SKIPPED_BANNER_MARGIN_DAYS
        })
        .map(|&(gacha_id, _)| gacha_id)
        .collect()
}

impl ConfirmedDateLookup {
    fn confirmed_end_date(&self, kind: ConfirmedTimelineKind, key: &str) -> Option<DateTime<Utc>> {
        self.end_dates.get(&(kind, key.to_string())).copied()
    }

    #[allow(non_snake_case)]
    fn csvEndDate(&self, kind: ConfirmedCsvKind, key: &str) -> Option<DateTime<Utc>> {
        self.csv_end_dates.get(&(kind, key.to_string())).copied()
    }

    #[allow(non_snake_case)]
    fn isHidden(&self, kind: ConfirmedCsvKind, key: &str) -> bool {
        !key.is_empty() && self.hidden.contains(&(kind, key.to_string()))
    }

    #[allow(non_snake_case)]
    fn isHiddenBanner(&self, kind: ConfirmedCsvKind, gacha_id: i64) -> bool {
        self.hidden.contains(&(kind, gacha_id.to_string()))
    }

    #[allow(non_snake_case)]
    fn isHiddenCampaign(&self, event: &TimelineCampaign) -> bool {
        self.isHidden(ConfirmedCsvKind::Campaign, &image_key(&event.image))
            || self.isHidden(ConfirmedCsvKind::Campaign, &event.campaign_id.to_string())
    }

    #[allow(non_snake_case)]
    fn isHiddenNewsEvent(&self, event: &NewsTimelineEvent) -> bool {
        if let Some(kind) = newsEventCsvKind(event.kind) {
            if self.isHidden(kind, &event.key) {
                return true;
            }
        }
        matches!(
            event.kind,
            NewsTimelineKind::UmaSanpo
                | NewsTimelineKind::HolidayCelebration
                | NewsTimelineKind::Campaign
        ) && self.isHidden(ConfirmedCsvKind::Campaign, &image_key(&event.key))
    }

    #[allow(non_snake_case)]
    fn removeCsvConfirmation(&mut self, kind: ConfirmedCsvKind, key: &str) {
        self.csv_end_dates.remove(&(kind, key.to_string()));
        match kind {
            ConfirmedCsvKind::Character => {
                if let Some(gacha_id) = parseConfirmedBannerId(key) {
                    self.character.remove(&gacha_id);
                    self.preliminary_characters.remove(&gacha_id);
                    self.character_end_dates.remove(&gacha_id);
                }
            }
            ConfirmedCsvKind::Support => {
                if let Some(gacha_id) = parseConfirmedBannerId(key) {
                    self.support.remove(&gacha_id);
                    self.preliminary_supports.remove(&gacha_id);
                    self.support_end_dates.remove(&gacha_id);
                }
            }
            ConfirmedCsvKind::Paid => {
                if let Some(gacha_id) = parseConfirmedBannerId(key) {
                    self.paid.remove(&gacha_id);
                    self.preliminary_paid.remove(&gacha_id);
                    self.paid_end_dates.remove(&gacha_id);
                }
            }
            ConfirmedCsvKind::Story => {
                let story_key = image_key(key);
                self.story.remove(&story_key);
                self.preliminary_story.remove(&story_key);
                self.end_dates
                    .remove(&(ConfirmedTimelineKind::Story, story_key));
            }
            ConfirmedCsvKind::Champions => {
                let champions_key = indexedEventKey("champions_meeting", key);
                self.champions.remove(&champions_key);
                self.preliminary_champions.remove(&champions_key);
                self.end_dates
                    .remove(&(ConfirmedTimelineKind::Champions, champions_key));
            }
            ConfirmedCsvKind::Legend => {
                let legend_key = indexedEventKey("legend_race", key);
                self.legend.remove(&legend_key);
                self.preliminary_legend.remove(&legend_key);
                self.end_dates
                    .remove(&(ConfirmedTimelineKind::Legend, legend_key));
            }
            ConfirmedCsvKind::Campaign => {
                let campaign_key = image_key(key);
                self.csv_campaigns.remove(&campaign_key);
                self.campaign.remove(&campaign_key);
                self.preliminary_campaign.remove(&campaign_key);
                self.end_dates
                    .remove(&(ConfirmedTimelineKind::Campaign, campaign_key));
            }
            ConfirmedCsvKind::UmaSanpo
            | ConfirmedCsvKind::HolidayCelebration
            | ConfirmedCsvKind::LeagueOfHeroes
            | ConfirmedCsvKind::MastersChallenge
            | ConfirmedCsvKind::TrainerSkillsTest
            | ConfirmedCsvKind::FactorResearch
            | ConfirmedCsvKind::StrongestTeam
            | ConfirmedCsvKind::RacingCarnival
            | ConfirmedCsvKind::TrainingScenario => {
                self.news_events.remove(key);
                let campaign_key = image_key(key);
                self.campaign.remove(&campaign_key);
                self.preliminary_campaign.remove(&campaign_key);
                self.end_dates
                    .remove(&(ConfirmedTimelineKind::Campaign, campaign_key));
            }
            ConfirmedCsvKind::Anniversary => {
                if let Some(index) = parseConfirmedAnniversaryIndex(key) {
                    self.anniversary.remove(&index);
                    self.preliminary_anniversary.remove(&index);
                }
            }
        }
    }
}

#[allow(non_snake_case)]
fn applyConfirmedDatesCsv(
    lookup: &mut ConfirmedDateLookup,
    input: &str,
    news_events: &[NewsTimelineEvent],
) -> Result<()> {
    let news_keys_by_kind = newsEventKeysByKind(news_events);
    for mut row in parseConfirmedBannerDates(input)? {
        if let Some((news_kind, index)) = newsEventCsvIndex(row.kind, &row.key) {
            if let Some(resolved_key) = news_keys_by_kind
                .get(&news_kind)
                .and_then(|keys| keys.get(index))
            {
                row.key = resolved_key.clone();
            }
        }
        let entry_key = (row.kind, row.key.clone());
        let Some(global_date) = row.global_date else {
            lookup.hidden.insert(entry_key);
            lookup.removeCsvConfirmation(row.kind, &row.key);
            continue;
        };
        lookup.hidden.remove(&entry_key);

        // A later row without an end date falls back to the projected end.
        match row.kind {
            ConfirmedCsvKind::Character => {
                if let Some(gacha_id) = parseConfirmedBannerId(&row.key) {
                    lookup.character.insert(gacha_id, global_date);
                    lookup.preliminary_characters.remove(&gacha_id);
                    lookup.skipped_characters.remove(&gacha_id);
                    lookup.absorbed_characters.remove(&gacha_id);
                    for merged in lookup.merged_character_gachas.values_mut() {
                        merged.retain(|&id| id != gacha_id);
                    }
                    lookup
                        .merged_character_gachas
                        .retain(|_, merged| !merged.is_empty());
                    match row.global_end_date {
                        Some(end_date) => {
                            lookup.character_end_dates.insert(gacha_id, end_date);
                        }
                        None => {
                            lookup.character_end_dates.remove(&gacha_id);
                        }
                    }
                }
            }
            ConfirmedCsvKind::Support => {
                if let Some(gacha_id) = parseConfirmedBannerId(&row.key) {
                    lookup.support.insert(gacha_id, global_date);
                    lookup.preliminary_supports.remove(&gacha_id);
                    lookup.skipped_supports.remove(&gacha_id);
                    lookup.absorbed_supports.remove(&gacha_id);
                    for merged in lookup.merged_support_gachas.values_mut() {
                        merged.retain(|&id| id != gacha_id);
                    }
                    lookup
                        .merged_support_gachas
                        .retain(|_, merged| !merged.is_empty());
                    match row.global_end_date {
                        Some(end_date) => {
                            lookup.support_end_dates.insert(gacha_id, end_date);
                        }
                        None => {
                            lookup.support_end_dates.remove(&gacha_id);
                        }
                    }
                }
            }
            ConfirmedCsvKind::Paid => {
                if let Some(gacha_id) = parseConfirmedBannerId(&row.key) {
                    lookup.paid.insert(gacha_id, global_date);
                    lookup.preliminary_paid.remove(&gacha_id);
                    match row.global_end_date {
                        Some(end_date) => {
                            lookup.paid_end_dates.insert(gacha_id, end_date);
                        }
                        None => {
                            lookup.paid_end_dates.remove(&gacha_id);
                        }
                    }
                }
            }
            ConfirmedCsvKind::Story => {
                let story_key = image_key(&row.key);
                lookup.story.insert(story_key.clone(), global_date);
                lookup.preliminary_story.remove(&story_key);
                match row.global_end_date {
                    Some(end_date) => {
                        lookup
                            .end_dates
                            .insert((ConfirmedTimelineKind::Story, story_key), end_date);
                    }
                    None => {
                        lookup
                            .end_dates
                            .remove(&(ConfirmedTimelineKind::Story, story_key));
                    }
                }
            }
            ConfirmedCsvKind::Champions => {
                let champions_key = indexedEventKey("champions_meeting", &row.key);
                lookup.champions.insert(champions_key.clone(), global_date);
                lookup.preliminary_champions.remove(&champions_key);
                match row.global_end_date {
                    Some(end_date) => {
                        lookup
                            .end_dates
                            .insert((ConfirmedTimelineKind::Champions, champions_key), end_date);
                    }
                    None => {
                        lookup
                            .end_dates
                            .remove(&(ConfirmedTimelineKind::Champions, champions_key));
                    }
                }
            }
            ConfirmedCsvKind::Legend => {
                let legend_key = indexedEventKey("legend_race", &row.key);
                lookup.legend.insert(legend_key.clone(), global_date);
                lookup.preliminary_legend.remove(&legend_key);
                match row.global_end_date {
                    Some(end_date) => {
                        lookup
                            .end_dates
                            .insert((ConfirmedTimelineKind::Legend, legend_key), end_date);
                    }
                    None => {
                        lookup
                            .end_dates
                            .remove(&(ConfirmedTimelineKind::Legend, legend_key));
                    }
                }
            }
            ConfirmedCsvKind::Campaign => {
                let campaign_key = image_key(&row.key);
                lookup
                    .csv_campaigns
                    .insert(campaign_key.clone(), global_date);
                lookup.preliminary_campaign.remove(&campaign_key);
                match row.global_end_date {
                    Some(end_date) => {
                        lookup
                            .csv_end_dates
                            .insert((ConfirmedCsvKind::Campaign, campaign_key), end_date);
                    }
                    None => {
                        lookup
                            .csv_end_dates
                            .remove(&(ConfirmedCsvKind::Campaign, campaign_key));
                    }
                }
            }
            ConfirmedCsvKind::UmaSanpo
            | ConfirmedCsvKind::HolidayCelebration
            | ConfirmedCsvKind::LeagueOfHeroes
            | ConfirmedCsvKind::MastersChallenge
            | ConfirmedCsvKind::TrainerSkillsTest
            | ConfirmedCsvKind::FactorResearch
            | ConfirmedCsvKind::StrongestTeam
            | ConfirmedCsvKind::RacingCarnival
            | ConfirmedCsvKind::TrainingScenario => {
                let campaign_key = image_key(&row.key);
                lookup
                    .hidden
                    .remove(&(ConfirmedCsvKind::Campaign, campaign_key.clone()));
                lookup.news_events.insert(row.key.clone(), global_date);
                lookup.preliminary_campaign.remove(&campaign_key);
                match row.global_end_date {
                    Some(end_date) => {
                        lookup.csv_end_dates.insert((row.kind, row.key), end_date);
                    }
                    None => {
                        lookup.csv_end_dates.remove(&(row.kind, row.key));
                    }
                }
            }
            ConfirmedCsvKind::Anniversary => {
                if let Some(index) = parseConfirmedAnniversaryIndex(&row.key) {
                    lookup.anniversary.insert(index, global_date);
                    lookup.preliminary_anniversary.remove(&index);
                }
            }
        }
    }
    Ok(())
}

fn matching_pickup_candidates(actual: &[i64], candidates: &[i64]) -> bool {
    !actual.is_empty()
        && !candidates.is_empty()
        && actual.iter().all(|card_id| candidates.contains(card_id))
}

fn character_banner_matches_timeline(
    banner: &CharacterBanner,
    timeline_banner: &TimelineCharacterBanner,
) -> bool {
    banner.gacha_id == timeline_banner.gacha_id
        && matchesOrExtendsPickupCardIds(&banner.pickup_card_ids, &timeline_banner.pickup_card_ids)
}

fn support_banner_matches_timeline(
    banner: &SupportBanner,
    timeline_banner: &TimelineSupportBanner,
) -> bool {
    banner.gacha_id == timeline_banner.gacha_id
        && matchesOrExtendsPickupCardIds(&banner.pickup_card_ids, &timeline_banner.pickup_card_ids)
}

fn paid_banner_matches_timeline(banner: &PaidBanner, timeline_banner: &TimelinePaidBanner) -> bool {
    banner.gacha_id == timeline_banner.gacha_id
        && banner.gacha_type == timeline_banner.gacha_type
        && banner.card_type == timeline_banner.card_type
        && same_pickup_card_ids(&banner.pickup_card_ids, &timeline_banner.pickup_card_ids)
}

/// Exact pickup equality, or a Global merged banner that keeps every JP pickup and adds more
/// (such as Global 30151 merging JP 30151 and JP 30155). Disjoint reused gacha IDs still reject.
#[allow(non_snake_case)]
fn matchesOrExtendsPickupCardIds(global: &[i64], jp: &[i64]) -> bool {
    if same_pickup_card_ids(global, jp) {
        return true;
    }
    !jp.is_empty() && jp.iter().all(|card_id| global.contains(card_id))
}

fn same_pickup_card_ids(left: &[i64], right: &[i64]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut left = left.to_vec();
    left.sort_unstable();
    let mut right = right.to_vec();
    right.sort_unstable();
    left == right
}

#[allow(non_snake_case)]
fn normalizedGlobalBannerEnd(
    start_at: DateTime<Utc>,
    end_at: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let adjusted = if end_at.timestamp() % 60 == 59 {
        end_at + Duration::seconds(1)
    } else {
        end_at
    };
    let duration_days = days_between(start_at, adjusted);
    (1..=MAX_GLOBAL_BANNER_DURATION_DAYS)
        .contains(&duration_days)
        .then_some(adjusted)
}

/// Updates JP timeline banners whose matched Global banner merged extra pickups, and marks any
/// nearby unconfirmed JP banner whose pickups were fully absorbed into that Global banner.
#[allow(non_snake_case)]
fn applyGlobalBannerOverrides(
    character_banners: &[CharacterBanner],
    support_banners: &[SupportBanner],
    timeline_character_banners: &mut [TimelineCharacterBanner],
    timeline_support_banners: &mut [TimelineSupportBanner],
    lookup: &mut ConfirmedDateLookup,
    preliminary_only: bool,
) {
    let mut character_merges: Vec<(i64, DateTime<Utc>, BTreeSet<i64>)> = Vec::new();
    for banner in character_banners {
        if preliminary_only && !lookup.preliminary_characters.contains(&banner.gacha_id) {
            continue;
        }
        let Some(timeline_banner) = timeline_character_banners
            .iter_mut()
            .find(|tb| character_banner_matches_timeline(banner, tb))
        else {
            continue;
        };
        let jp_set: BTreeSet<i64> = timeline_banner.pickup_card_ids.iter().copied().collect();
        let added: BTreeSet<i64> = banner
            .pickup_card_ids
            .iter()
            .copied()
            .filter(|id| !jp_set.contains(id))
            .collect();
        if !added.is_empty() {
            timeline_banner.pickup_card_ids = banner.pickup_card_ids.clone();
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.character_end_dates.insert(banner.gacha_id, end);
            }
            character_merges.push((timeline_banner.gacha_id, timeline_banner.start_at, added));
        } else if preliminary_only {
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.character_end_dates.insert(banner.gacha_id, end);
            }
        }
    }
    for (primary_id, primary_jp_start, added) in character_merges {
        for other in timeline_character_banners.iter() {
            if other.gacha_id == primary_id
                || lookup.character.contains_key(&other.gacha_id)
                || other.pickup_card_ids.is_empty()
            {
                continue;
            }
            let within_window = (other.start_at - primary_jp_start).num_days().abs()
                <= MERGED_BANNER_JP_WINDOW_DAYS;
            if within_window
                && other
                    .pickup_card_ids
                    .iter()
                    .all(|card_id| added.contains(card_id))
            {
                lookup.absorbed_characters.insert(other.gacha_id);
                let merged = lookup
                    .merged_character_gachas
                    .entry(primary_id)
                    .or_default();
                if !merged.contains(&other.gacha_id) {
                    merged.push(other.gacha_id);
                }
            }
        }
    }

    let mut support_merges: Vec<(i64, DateTime<Utc>, BTreeSet<i64>)> = Vec::new();
    for banner in support_banners {
        if preliminary_only && !lookup.preliminary_supports.contains(&banner.gacha_id) {
            continue;
        }
        let Some(timeline_banner) = timeline_support_banners
            .iter_mut()
            .find(|tb| support_banner_matches_timeline(banner, tb))
        else {
            continue;
        };
        let jp_set: BTreeSet<i64> = timeline_banner.pickup_card_ids.iter().copied().collect();
        let added: BTreeSet<i64> = banner
            .pickup_card_ids
            .iter()
            .copied()
            .filter(|id| !jp_set.contains(id))
            .collect();
        if !added.is_empty() {
            timeline_banner.pickup_card_ids = banner.pickup_card_ids.clone();
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.support_end_dates.insert(banner.gacha_id, end);
            }
            support_merges.push((timeline_banner.gacha_id, timeline_banner.start_at, added));
        } else if preliminary_only {
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.support_end_dates.insert(banner.gacha_id, end);
            }
        }
    }
    for (primary_id, primary_jp_start, added) in support_merges {
        for other in timeline_support_banners.iter() {
            if other.gacha_id == primary_id
                || lookup.support.contains_key(&other.gacha_id)
                || other.pickup_card_ids.is_empty()
            {
                continue;
            }
            let within_window = (other.start_at - primary_jp_start).num_days().abs()
                <= MERGED_BANNER_JP_WINDOW_DAYS;
            if within_window
                && other
                    .pickup_card_ids
                    .iter()
                    .all(|card_id| added.contains(card_id))
            {
                lookup.absorbed_supports.insert(other.gacha_id);
                let merged = lookup.merged_support_gachas.entry(primary_id).or_default();
                if !merged.contains(&other.gacha_id) {
                    merged.push(other.gacha_id);
                }
            }
        }
    }
}

/// Adds confirmations present only in an unreleased early CDN master and marks them preliminary.
#[allow(non_snake_case)]
fn applyEarlyConfirmations(
    early: &PreliminaryMasterInput<'_>,
    timeline_character_banners: &mut [TimelineCharacterBanner],
    timeline_support_banners: &mut [TimelineSupportBanner],
    timeline_paid_banners: &[TimelinePaidBanner],
    additional_gacha_banners: &[AdditionalGachaBanner],
    early_master_dates: Vec<ConfirmedTimelineDate>,
    lookup: &mut ConfirmedDateLookup,
) {
    for banner in &early.character_banners {
        if lookup.character.contains_key(&banner.gacha_id) {
            continue;
        }
        let matches = timeline_character_banners
            .iter()
            .any(|timeline_banner| character_banner_matches_timeline(banner, timeline_banner))
            || additional_gacha_banners.iter().any(|additional| {
                additional.kind == AdditionalGachaKind::Character
                    && additional.gacha_id == banner.gacha_id
                    && matching_pickup_candidates(
                        &banner.pickup_card_ids,
                        &additional.pickup_card_ids,
                    )
            });
        if matches {
            lookup.character.insert(banner.gacha_id, banner.start_at);
            lookup.preliminary_characters.insert(banner.gacha_id);
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.character_end_dates.insert(banner.gacha_id, end);
            }
        }
    }
    for banner in &early.support_banners {
        if lookup.support.contains_key(&banner.gacha_id) {
            continue;
        }
        let matches = timeline_support_banners
            .iter()
            .any(|timeline_banner| support_banner_matches_timeline(banner, timeline_banner))
            || additional_gacha_banners.iter().any(|additional| {
                additional.kind == AdditionalGachaKind::Support
                    && additional.gacha_id == banner.gacha_id
                    && matching_pickup_candidates(
                        &banner.pickup_card_ids,
                        &additional.pickup_card_ids,
                    )
            });
        if matches {
            lookup.support.insert(banner.gacha_id, banner.start_at);
            lookup.preliminary_supports.insert(banner.gacha_id);
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.support_end_dates.insert(banner.gacha_id, end);
            }
        }
    }
    for banner in &early.paid_banners {
        if lookup.paid.contains_key(&banner.gacha_id) {
            continue;
        }
        if timeline_paid_banners
            .iter()
            .any(|timeline_banner| paid_banner_matches_timeline(banner, timeline_banner))
        {
            lookup.paid.insert(banner.gacha_id, banner.start_at);
            lookup.preliminary_paid.insert(banner.gacha_id);
            if let Some(end) = normalizedGlobalBannerEnd(banner.start_at, banner.end_at) {
                lookup.paid_end_dates.insert(banner.gacha_id, end);
            }
        }
    }

    for date in early_master_dates {
        let (confirmed, preliminary) = match date.kind {
            ConfirmedTimelineKind::Story => (&mut lookup.story, &mut lookup.preliminary_story),
            ConfirmedTimelineKind::Champions => {
                (&mut lookup.champions, &mut lookup.preliminary_champions)
            }
            ConfirmedTimelineKind::Legend => (&mut lookup.legend, &mut lookup.preliminary_legend),
            ConfirmedTimelineKind::Campaign => {
                (&mut lookup.campaign, &mut lookup.preliminary_campaign)
            }
        };
        if let std::collections::btree_map::Entry::Vacant(slot) = confirmed.entry(date.key.clone())
        {
            slot.insert(date.global_date);
            preliminary.insert(date.key.clone());
            lookup
                .end_dates
                .insert((date.kind, date.key), date.global_end_date);
        }
    }

    applyGlobalBannerOverrides(
        &early.character_banners,
        &early.support_banners,
        timeline_character_banners,
        timeline_support_banners,
        lookup,
        true,
    );
}

/// The timeline's own share of the resource version: its algorithm, any external confirmed dates
/// CSV override file, and the mission campaigns it reads. The masters and the other store files
/// it reads are hashed beside it.
pub(crate) fn version_hash() -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "timeline_algorithm_version={}\n",
        TIMELINE_ALGORITHM_VERSION
    ));
    if let Some(csv) = confirmedBannerDatesCsvSource()? {
        hasher.update(b"# external confirmed dates\n");
        hasher.update(normalizeConfirmedDatesCsv(&csv).as_bytes());
    }
    hasher.update(b"\n# bundled mission campaigns\n");
    hasher.update(store::bytes(StoreFile::TimelineCampaigns));
    Ok(hex::encode(hasher.finalize()))
}

#[allow(non_snake_case)]
pub(crate) fn validateConfirmedDatesCsv(input: &str) -> Result<()> {
    parseConfirmedBannerDates(input).map(|_| ())
}

#[allow(non_snake_case)]
pub(crate) fn normalizeConfirmedDatesCsv(value: &str) -> String {
    let mut normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    if !normalized.ends_with('\n') {
        normalized.push('\n');
    }
    normalized
}

#[allow(non_snake_case)]
fn confirmedBannerDatesCsvSource() -> Result<Option<String>> {
    let Ok(path) = env::var("CONFIRMED_BANNER_DATES_PATH") else {
        return Ok(None);
    };
    let path = path.trim();
    if path.is_empty() || !Path::new(path).exists() {
        return Ok(None);
    }
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read confirmed banner dates from {path}"))?;
    Ok(Some(contents))
}

#[allow(non_snake_case)]
fn parseConfirmedBannerDates(input: &str) -> Result<Vec<ConfirmedCsvRow>> {
    let mut dates = Vec::new();

    for (line_index, line) in input.lines().enumerate() {
        let line_number = line_index + 1;
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }

        // A leading '-' hides the row, so any dates after the key are ignored.
        let (excluded, line) = match line.strip_prefix('-') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };

        let fields = line.split(',').map(str::trim).collect::<Vec<_>>();
        let min_fields = if excluded { 2 } else { 3 };
        if !(min_fields..=4).contains(&fields.len()) {
            anyhow::bail!(
                "confirmed_global_banner_dates.csv line {line_number} must be type,banner,date-or-hidden[,end-date] or -type,banner"
            );
        }

        let kind = parseConfirmedCsvKind(fields[0]).with_context(|| {
            format!(
                "invalid confirmed timeline type on line {line_number}: {}",
                fields[0]
            )
        })?;
        let key = parseConfirmedCsvKey(kind, fields[1]).with_context(|| {
            format!(
                "invalid confirmed timeline key on line {line_number}: {}",
                fields[1]
            )
        })?;

        let global_date = if excluded
            || matches!(
                fields[2].to_ascii_lowercase().as_str(),
                "hidden" | "hide" | "excluded" | "exclude"
            ) {
            None
        } else {
            Some(parseConfirmedGlobalDate(fields[2]).with_context(|| {
                format!(
                    "invalid confirmed timeline date or hidden value on line {line_number}: {}",
                    fields[2]
                )
            })?)
        };
        let global_end_date = match fields.get(3) {
            Some(value) if !excluded => Some(
                parseConfirmedEndDate(kind, global_date, value).with_context(|| {
                    format!("invalid confirmed timeline end date on line {line_number}: {value}")
                })?,
            ),
            _ => None,
        };

        dates.push(ConfirmedCsvRow {
            kind,
            key,
            global_date,
            global_end_date,
        });
    }

    Ok(dates)
}

#[allow(non_snake_case)]
fn parseConfirmedEndDate(
    kind: ConfirmedCsvKind,
    global_date: Option<DateTime<Utc>>,
    value: &str,
) -> Result<DateTime<Utc>> {
    let Some(global_date) = global_date else {
        anyhow::bail!("hidden rows cannot have an end date");
    };
    if kind == ConfirmedCsvKind::Anniversary {
        anyhow::bail!("anniversary rows cannot have an end date");
    }

    let end_date = parseConfirmedGlobalDate(value)?;
    if end_date <= global_date {
        anyhow::bail!("end date must be after the start date");
    }
    Ok(end_date)
}

#[allow(non_snake_case)]
fn parseConfirmedCsvKind(value: &str) -> Option<ConfirmedCsvKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "character" | "char" => Some(ConfirmedCsvKind::Character),
        "support" | "support_card" | "support-card" => Some(ConfirmedCsvKind::Support),
        "paid" | "paid_gacha" | "paid-gacha" => Some(ConfirmedCsvKind::Paid),
        "story" | "story_event" | "story-event" => Some(ConfirmedCsvKind::Story),
        "champions" | "champions_meeting" | "champions-meeting" | "champion" => {
            Some(ConfirmedCsvKind::Champions)
        }
        "legend" | "legend_race" | "legend-race" => Some(ConfirmedCsvKind::Legend),
        "campaign" | "mission_campaign" | "mission-campaign" => Some(ConfirmedCsvKind::Campaign),
        "uma_sanpo" | "uma-sanpo" | "uma_outing" | "uma-outing" => Some(ConfirmedCsvKind::UmaSanpo),
        "holiday_celebration" | "holiday-celebration" => Some(ConfirmedCsvKind::HolidayCelebration),
        "league_of_heroes" | "league-of-heroes" | "loh" => Some(ConfirmedCsvKind::LeagueOfHeroes),
        "masters_challenge" | "masters-challenge" | "masters" => {
            Some(ConfirmedCsvKind::MastersChallenge)
        }
        "trainer_skills_test" | "trainer-skills-test" | "skills_test" | "skills-test" => {
            Some(ConfirmedCsvKind::TrainerSkillsTest)
        }
        "factor_research" | "factor-research" | "tachyon" => Some(ConfirmedCsvKind::FactorResearch),
        "strongest_team" | "strongest-team" => Some(ConfirmedCsvKind::StrongestTeam),
        "racing_carnival" | "racing-carnival" => Some(ConfirmedCsvKind::RacingCarnival),
        "training_scenario" | "training-scenario" | "scenario" => {
            Some(ConfirmedCsvKind::TrainingScenario)
        }
        "anniversary" | "anniv" | "half_anniversary" | "half-anniversary" => {
            Some(ConfirmedCsvKind::Anniversary)
        }
        _ => None,
    }
}

#[allow(non_snake_case)]
fn parseConfirmedCsvKey(kind: ConfirmedCsvKind, value: &str) -> Option<String> {
    if value.trim().is_empty() {
        return None;
    }
    match kind {
        ConfirmedCsvKind::Character | ConfirmedCsvKind::Support | ConfirmedCsvKind::Paid => {
            parseConfirmedBannerId(value).map(|id| id.to_string())
        }
        ConfirmedCsvKind::Story | ConfirmedCsvKind::Campaign => {
            let key = image_key(value);
            (!key.is_empty()).then_some(key)
        }
        ConfirmedCsvKind::Champions => {
            let key = indexedEventKey("champions_meeting", value);
            key.strip_prefix("champions_meeting_")
                .is_some_and(|suffix| !suffix.is_empty())
                .then_some(key)
        }
        ConfirmedCsvKind::Legend => {
            let key = indexedEventKey("legend_race", value);
            key.strip_prefix("legend_race_")
                .is_some_and(|suffix| !suffix.is_empty())
                .then_some(key)
        }
        ConfirmedCsvKind::UmaSanpo => newsEventConfirmationKey("uma-sanpo", value),
        ConfirmedCsvKind::HolidayCelebration => {
            newsEventConfirmationKey("holiday-celebration", value)
        }
        ConfirmedCsvKind::LeagueOfHeroes => newsEventConfirmationKey("league-of-heroes", value),
        ConfirmedCsvKind::MastersChallenge => newsEventConfirmationKey("masters-challenge", value),
        ConfirmedCsvKind::TrainerSkillsTest => {
            newsEventConfirmationKey("trainer-skills-test", value)
        }
        ConfirmedCsvKind::FactorResearch => newsEventConfirmationKey("factor-research", value),
        ConfirmedCsvKind::StrongestTeam => newsEventConfirmationKey("strongest-team", value),
        ConfirmedCsvKind::RacingCarnival => newsEventConfirmationKey("racing-carnival", value),
        ConfirmedCsvKind::TrainingScenario => newsEventConfirmationKey("training-scenario", value),
        ConfirmedCsvKind::Anniversary => {
            parseConfirmedAnniversaryIndex(value).map(|index| index.to_string())
        }
    }
}

#[allow(non_snake_case)]
fn newsEventCsvSpec(kind: ConfirmedCsvKind) -> Option<(NewsTimelineKind, &'static str)> {
    match kind {
        ConfirmedCsvKind::UmaSanpo => Some((NewsTimelineKind::UmaSanpo, "uma-sanpo")),
        ConfirmedCsvKind::HolidayCelebration => {
            Some((NewsTimelineKind::HolidayCelebration, "holiday-celebration"))
        }
        ConfirmedCsvKind::LeagueOfHeroes => {
            Some((NewsTimelineKind::LeagueOfHeroes, "league-of-heroes"))
        }
        ConfirmedCsvKind::MastersChallenge => {
            Some((NewsTimelineKind::MastersChallenge, "masters-challenge"))
        }
        ConfirmedCsvKind::TrainerSkillsTest => {
            Some((NewsTimelineKind::TrainerSkillsTest, "trainer-skills-test"))
        }
        ConfirmedCsvKind::FactorResearch => {
            Some((NewsTimelineKind::FactorResearch, "factor-research"))
        }
        ConfirmedCsvKind::StrongestTeam => {
            Some((NewsTimelineKind::StrongestTeam, "strongest-team"))
        }
        ConfirmedCsvKind::RacingCarnival => {
            Some((NewsTimelineKind::RacingCarnival, "racing-carnival"))
        }
        ConfirmedCsvKind::TrainingScenario => {
            Some((NewsTimelineKind::TrainingScenario, "training-scenario"))
        }
        ConfirmedCsvKind::Character
        | ConfirmedCsvKind::Support
        | ConfirmedCsvKind::Paid
        | ConfirmedCsvKind::Story
        | ConfirmedCsvKind::Champions
        | ConfirmedCsvKind::Legend
        | ConfirmedCsvKind::Campaign
        | ConfirmedCsvKind::Anniversary => None,
    }
}

#[allow(non_snake_case)]
fn newsEventCsvIndex(kind: ConfirmedCsvKind, key: &str) -> Option<(NewsTimelineKind, usize)> {
    let (news_kind, prefix) = newsEventCsvSpec(kind)?;
    let suffix = key.strip_prefix(prefix)?.strip_prefix('-')?;
    if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return suffix.parse::<usize>().ok().map(|index| (news_kind, index));
    }
    None
}

#[allow(non_snake_case)]
fn newsEventKeysByKind(
    news_events: &[NewsTimelineEvent],
) -> BTreeMap<NewsTimelineKind, Vec<String>> {
    let mut by_kind: BTreeMap<NewsTimelineKind, Vec<&NewsTimelineEvent>> = BTreeMap::new();
    for event in news_events {
        by_kind.entry(event.kind).or_default().push(event);
    }
    by_kind
        .into_iter()
        .map(|(kind, mut events)| {
            events.sort_by(|left, right| {
                left.start_at
                    .cmp(&right.start_at)
                    .then_with(|| left.key.cmp(&right.key))
                    .then_with(|| left.source_post_id.cmp(&right.source_post_id))
            });
            (
                kind,
                events.into_iter().map(|event| event.key.clone()).collect(),
            )
        })
        .collect()
}

#[allow(non_snake_case)]
fn newsEventConfirmationKey(prefix: &str, value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase().replace('_', "-");
    let value = value.strip_prefix("news-event-").unwrap_or(&value);
    if value.is_empty() {
        return None;
    }
    let suffix = match value.strip_prefix(prefix) {
        Some(rest) => rest.strip_prefix('-')?,
        None => value,
    };
    if suffix.is_empty() || suffix.starts_with('-') {
        return None;
    }
    if suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        let index = suffix.parse::<usize>().ok()?;
        return Some(format!("{prefix}-{index}"));
    }
    Some(format!("{prefix}-{suffix}"))
}

#[allow(non_snake_case)]
fn parseConfirmedAnniversaryIndex(value: &str) -> Option<u32> {
    let key = image_key(value)
        .replace("half_anniversary_", "")
        .replace("anniversary_", "");
    let index = key.parse::<u32>().ok()?;
    (index > 0).then_some(index)
}

#[allow(non_snake_case)]
fn parseConfirmedBannerId(value: &str) -> Option<i64> {
    gachaIdFromImageStem(image_stem(value.trim()))
}

#[allow(non_snake_case)]
fn indexedEventKey(prefix: &str, value: &str) -> String {
    let value = image_key(value);
    if value.starts_with(prefix) {
        value
    } else {
        format!("{prefix}_{value}")
    }
}

#[allow(non_snake_case)]
fn parseConfirmedGlobalDate(value: &str) -> Result<DateTime<Utc>> {
    if value.contains('T') {
        return Ok(DateTime::parse_from_rfc3339(value)
            .with_context(|| format!("failed to parse confirmed ISO date {value}"))?
            .with_timezone(&Utc));
    }

    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .with_context(|| format!("confirmed date must be YYYY-MM-DD or RFC3339: {value}"))?;
    Ok(utc_date(date.year(), date.month(), date.day(), 22))
}

#[allow(non_snake_case)]
fn gachaIdFromImageStem(stem: &str) -> Option<i64> {
    stem.rsplit('_').next().unwrap_or(stem).parse().ok()
}

fn image_key(value: &str) -> String {
    image_stem(value.trim()).to_ascii_lowercase()
}

fn champions_key(index: usize) -> String {
    format!("champions_meeting_{index}")
}

fn legend_key(index: usize) -> String {
    format!("legend_race_{index}")
}

fn calculate_global_date(
    jp_date: DateTime<Utc>,
    confirmed_global_date: Option<DateTime<Utc>>,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> DatePrediction {
    calculateGlobalDateWithStatus(
        jp_date,
        confirmed_global_date,
        false,
        anchors,
        observed_rate,
    )
}

#[allow(non_snake_case)]
fn calculateGlobalDateWithStatus(
    jp_date: DateTime<Utc>,
    confirmed_global_date: Option<DateTime<Utc>>,
    is_preliminary: bool,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> DatePrediction {
    if let Some(global_date) = confirmed_global_date {
        return DatePrediction {
            global_date,
            kind: if is_preliminary {
                PredictionKind::Preliminary
            } else {
                PredictionKind::Confirmed
            },
            acceleration_rate: None,
            schedule_adjustment_days: None,
            anchor_jp_date: None,
            anchor_global_date: None,
        };
    }

    let normalized_jp_date = normalize_to_midnight_utc(jp_date);
    if anchors.is_empty() {
        return fallback_prediction(normalized_jp_date);
    }

    let mut sorted_by_jp = anchors.to_vec();
    sorted_by_jp.sort_by_key(|anchor| (anchor.jp, anchor.global));
    let most_recent_anchor = anchors
        .iter()
        .max_by_key(|anchor| anchor.global)
        .expect("anchors should not be empty");

    let mut before = None;
    let mut after = None;
    for anchor in &sorted_by_jp {
        if anchor.jp <= normalized_jp_date {
            before = Some(anchor);
        } else {
            after = Some(anchor);
            break;
        }
    }

    if let (Some(before), Some(after)) = (before, after) {
        let jp_range = (after.jp - before.jp).num_milliseconds();
        if jp_range > 0 {
            let global_range = (after.global - before.global).num_milliseconds();
            let jp_progress = (normalized_jp_date - before.jp).num_milliseconds();
            let global_progress =
                ((global_range as f64) * (jp_progress as f64) / (jp_range as f64)).round() as i64;
            let calculated = before.global + Duration::milliseconds(global_progress);
            return DatePrediction {
                global_date: normalize_to_release_hour(calculated),
                kind: PredictionKind::Interpolated,
                acceleration_rate: Some(round_rate(observed_rate)),
                schedule_adjustment_days: None,
                anchor_jp_date: Some(before.jp),
                anchor_global_date: Some(before.global),
            };
        }
    }

    if let Some(before) = before {
        let anchor = if normalized_jp_date >= most_recent_anchor.jp {
            most_recent_anchor
        } else {
            before
        };
        let jp_days_after = days_between(anchor.jp, normalized_jp_date);
        let global_days_after = (jp_days_after as f64 / observed_rate).round() as i64;
        let calculated = anchor.global + Duration::days(global_days_after);
        return DatePrediction {
            global_date: normalize_to_release_hour(calculated),
            kind: PredictionKind::Extrapolated,
            acceleration_rate: Some(round_rate(observed_rate)),
            schedule_adjustment_days: None,
            anchor_jp_date: Some(anchor.jp),
            anchor_global_date: Some(anchor.global),
        };
    }

    if let Some(after) = after {
        let jp_days_before = days_between(normalized_jp_date, after.jp);
        let global_days_before = (jp_days_before as f64 / observed_rate).round() as i64;
        let calculated = after.global - Duration::days(global_days_before);
        return DatePrediction {
            global_date: normalize_to_release_hour(calculated),
            kind: PredictionKind::Extrapolated,
            acceleration_rate: Some(round_rate(observed_rate)),
            schedule_adjustment_days: None,
            anchor_jp_date: Some(after.jp),
            anchor_global_date: Some(after.global),
        };
    }

    fallback_prediction(normalized_jp_date)
}

fn fallback_prediction(jp_date: DateTime<Utc>) -> DatePrediction {
    let days_since_jp_launch = days_between(jp_launch_date(), jp_date);
    let adjusted_days = (days_since_jp_launch as f64 / FALLBACK_ACCELERATION_RATE).floor() as i64;
    let calculated = global_launch_date() + Duration::days(adjusted_days);
    DatePrediction {
        global_date: normalize_to_release_hour(calculated),
        kind: PredictionKind::Fallback,
        acceleration_rate: Some(FALLBACK_ACCELERATION_RATE),
        schedule_adjustment_days: None,
        anchor_jp_date: None,
        anchor_global_date: None,
    }
}

fn calculate_recent_acceleration_rate(anchors: &[CalibrationAnchor]) -> f64 {
    if anchors.len() < 2 {
        return FALLBACK_ACCELERATION_RATE;
    }

    let mut sorted = anchors.to_vec();
    sorted.sort_by_key(|anchor| (anchor.global, anchor.jp));
    let most_recent_global = sorted
        .last()
        .expect("anchors should have at least two values")
        .global;
    let cutoff = most_recent_global - Duration::days(RECENT_ANCHOR_WINDOW_DAYS);
    let mut dates_to_use = sorted
        .iter()
        .filter(|anchor| anchor.global >= cutoff)
        .cloned()
        .collect::<Vec<_>>();

    if dates_to_use.len() < 4 {
        dates_to_use = sorted
            .into_iter()
            .rev()
            .take(FALLBACK_RECENT_ANCHORS)
            .collect::<Vec<_>>();
        dates_to_use.reverse();
    }

    calculate_rate_from_dates(&dates_to_use).unwrap_or(FALLBACK_ACCELERATION_RATE)
}

fn calculate_rate_from_dates(dates_to_use: &[CalibrationAnchor]) -> Option<f64> {
    if dates_to_use.len() < 2 {
        return None;
    }

    // Theil-Sen median slope across anchor pairs resists single-month anniversary swings and outlier gaps.
    let mut slopes = Vec::with_capacity(dates_to_use.len() * (dates_to_use.len() - 1) / 2);

    for left_index in 0..dates_to_use.len() {
        let left = &dates_to_use[left_index];
        let left_global = normalize_to_midnight_utc(left.global);

        for right in &dates_to_use[(left_index + 1)..] {
            let jp_days = days_between(left.jp, right.jp);
            let global_days = days_between(left_global, normalize_to_midnight_utc(right.global));
            if jp_days <= 0 || global_days <= 0 {
                continue;
            }

            slopes.push(jp_days as f64 / global_days as f64);
        }
    }

    if slopes.is_empty() {
        return None;
    }

    slopes.sort_by(|a, b| a.total_cmp(b));
    let middle = slopes.len() / 2;
    let median_rate = if slopes.len() % 2 == 0 {
        (slopes[middle - 1] + slopes[middle]) / 2.0
    } else {
        slopes[middle]
    };

    Some(clamp_rate(median_rate))
}

fn unique_sorted_anchors(anchors: &[CalibrationAnchor]) -> Vec<CalibrationAnchor> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();

    for anchor in anchors {
        let key = (anchor.jp.timestamp(), anchor.global.timestamp());
        if seen.insert(key) {
            unique.push(anchor.clone());
        }
    }

    unique.sort_by_key(|anchor| (anchor.jp, anchor.global));
    unique
}

fn monotonic_schedule_anchors(anchors: &[CalibrationAnchor]) -> Vec<CalibrationAnchor> {
    let mut latest_global = None;
    let mut monotonic = Vec::new();

    for anchor in unique_sorted_anchors(anchors) {
        if latest_global.map_or(true, |global| anchor.global >= global) {
            latest_global = Some(anchor.global);
            monotonic.push(anchor);
        }
    }

    monotonic
}

fn timeline_anniversaries(
    events: &[BannerTimelineEvent],
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
) -> Vec<TimelineAnniversary> {
    let end_date = events
        .iter()
        .map(|event| event.global_release_date)
        .max()
        .map(|latest| latest + Duration::days(14))
        .unwrap_or_else(global_timeline_start_date);
    let latest_confirmed_jp = events
        .iter()
        .filter(|event| event.is_confirmed)
        .map(|event| normalize_to_midnight_utc(event.jp_release_date))
        .max();

    timeline_anniversaries_through(
        end_date,
        confirmed_dates,
        anchors,
        observed_rate,
        latest_confirmed_jp,
    )
}

fn timeline_anniversaries_through(
    end_date: DateTime<Utc>,
    confirmed_dates: &ConfirmedDateLookup,
    anchors: &[CalibrationAnchor],
    observed_rate: f64,
    latest_confirmed_jp: Option<DateTime<Utc>>,
) -> Vec<TimelineAnniversary> {
    let mut anniversaries = Vec::new();
    let mut index = 1;

    loop {
        let jp_date = projected_jp_anniversary_date(index);
        let confirmed_global_date = confirmed_dates.anniversary.get(&index).copied();
        let is_preliminary = confirmed_global_date.is_some()
            && confirmed_dates.preliminary_anniversary.contains(&index);
        let prediction = calculateGlobalDateWithStatus(
            jp_date,
            confirmed_global_date,
            is_preliminary,
            anchors,
            observed_rate,
        );
        let global_date = prediction.global_date;

        if global_date > end_date {
            break;
        }

        if confirmed_dates.isHidden(ConfirmedCsvKind::Anniversary, &index.to_string()) {
            index += 1;
            continue;
        }

        anniversaries.push(TimelineAnniversary {
            index,
            label: anniversary_label(index),
            jp_date,
            global_date,
            is_confirmed: confirmed_global_date.is_some() && !is_preliminary,
            is_preliminary,
            schedule_adjustment_days: None,
        });

        index += 1;
    }

    apply_closed_anniversary_adjustment(&mut anniversaries, confirmed_dates, latest_confirmed_jp);
    anniversaries
}

fn apply_closed_anniversary_adjustment(
    anniversaries: &mut [TimelineAnniversary],
    confirmed_dates: &ConfirmedDateLookup,
    latest_confirmed_jp: Option<DateTime<Utc>>,
) {
    let Some(schedule_floor) = latest_closed_global_month(confirmed_dates)
        .map(|(year, month)| first_release_after_global_month(year, month))
    else {
        return;
    };

    let Some(first_unconfirmed) = anniversaries
        .iter()
        .filter(|anniversary| {
            !anniversary.is_confirmed
                && !anniversary.is_preliminary
                && latest_confirmed_jp.map_or(true, |latest_jp| {
                    normalize_to_midnight_utc(anniversary.jp_date) >= latest_jp
                })
                && anniversary.global_date < schedule_floor
        })
        .min_by_key(|anniversary| (anniversary.global_date, anniversary.index))
    else {
        return;
    };

    let first_unconfirmed_index = first_unconfirmed.index;
    let shift = schedule_floor - first_unconfirmed.global_date;
    if shift <= Duration::zero() {
        return;
    }

    let adjustment_days = shift.num_days();
    for anniversary in anniversaries.iter_mut().filter(|anniversary| {
        !anniversary.is_confirmed
            && !anniversary.is_preliminary
            && anniversary.index >= first_unconfirmed_index
    }) {
        anniversary.global_date += shift;
        anniversary.schedule_adjustment_days =
            Some(anniversary.schedule_adjustment_days.unwrap_or_default() + adjustment_days);
    }
}

fn anniversary_label(index: u32) -> String {
    if index % 2 == 0 {
        format!("{} Year Anniversary", index / 2)
    } else {
        format!("{}.5 Year Anniversary", index / 2)
    }
}

fn projected_jp_anniversary_date(index: u32) -> DateTime<Utc> {
    add_calendar_months(jp_launch_date(), index * 6, 0)
}

fn add_calendar_months(date: DateTime<Utc>, months: u32, hour: u32) -> DateTime<Utc> {
    let total_months = date.year() * 12 + date.month0() as i32 + months as i32;
    let year = total_months.div_euclid(12);
    let month = total_months.rem_euclid(12) as u32 + 1;
    let day = date.day().min(days_in_month(year, month));

    utc_date(year, month, day, hour)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_of_next_month = NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .expect("next month from valid year/month should be valid");

    (first_of_next_month - Duration::days(1)).day()
}

fn image_stem(image: &str) -> &str {
    if let Some((stem, extension)) = image.rsplit_once('.') {
        if extension.eq_ignore_ascii_case("png") || extension.eq_ignore_ascii_case("webp") {
            return stem;
        }
    }

    image
}

fn webp_image_reference(image: &str) -> String {
    let stem = image_stem(image);
    if stem.is_empty() {
        String::new()
    } else {
        format!("{stem}.webp")
    }
}

impl DatePrediction {
    fn into_info(self) -> PredictionInfo {
        PredictionInfo {
            kind: self.kind,
            acceleration_rate: self.acceleration_rate,
            schedule_adjustment_days: self.schedule_adjustment_days,
            calendar_likelihood: None,
            anchor_jp_date: self.anchor_jp_date,
            anchor_global_date: self.anchor_global_date,
        }
    }
}

fn load_timeline_character_banners() -> Result<Vec<TimelineCharacterBanner>> {
    let raw_banners: Vec<RawTimelineCharacterBanner> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelineCharacterBanners))
            .context("failed to parse store file timeline_character_banners.json")?;

    raw_banners
        .into_iter()
        .map(|banner| {
            Ok(TimelineCharacterBanner {
                gacha_id: banner.gacha_id,
                year: banner.year,
                image: webp_image_reference(&banner.image),
                image_path: webp_image_reference(&banner.image_path),
                start_at: parse_timeline_date(&banner.start_date)?,
                end_at: parse_timeline_date(&banner.end_date)?,
                pickup_card_ids: banner.pickup_card_ids,
            })
        })
        .collect()
}

fn load_timeline_support_banners() -> Result<Vec<TimelineSupportBanner>> {
    let raw_banners: Vec<RawTimelineSupportBanner> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelineSupportBanners))
            .context("failed to parse store file timeline_support_banners.json")?;

    raw_banners
        .into_iter()
        .map(|banner| {
            let image = webp_image_reference(&banner.image);
            Ok(TimelineSupportBanner {
                gacha_id: banner.gacha_id,
                year: banner.year,
                image_path: format!("assets/images/support/banner/{image}"),
                image,
                start_at: parse_timeline_date(&banner.start_date)?,
                end_at: parse_timeline_date(&banner.end_date)?,
                pickup_card_ids: banner.pickup_card_ids,
            })
        })
        .collect()
}

fn load_timeline_paid_banners() -> Result<Vec<TimelinePaidBanner>> {
    let raw_banners: Vec<RawTimelinePaidBanner> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelinePaidBanners))
            .context("failed to parse store file timeline_paid_banners.json")?;

    raw_banners
        .into_iter()
        .map(|banner| {
            let image = webp_image_reference(&banner.image);
            Ok(TimelinePaidBanner {
                gacha_id: banner.gacha_id,
                gacha_type: banner.gacha_type,
                card_type: banner.card_type,
                year: banner.year,
                image_path: format!("assets/images/paid/banner/{image}"),
                image,
                start_at: parse_timeline_date(&banner.start_date)?,
                end_at: parse_timeline_date(&banner.end_date)?,
                pickup_card_ids: banner.pickup_card_ids,
            })
        })
        .collect()
}

/// Adds JP's gachas the curated lists have not reached yet, from JP's master, and returns their
/// ids. Their pictures keep the paths the news archive gave them, so pictures already published
/// stay linked.
fn append_jp_master_banners(
    master_gachas: &[crate::jp_names::JpGacha],
    characters: &mut Vec<TimelineCharacterBanner>,
    supports: &mut Vec<TimelineSupportBanner>,
    paid: &mut Vec<TimelinePaidBanner>,
) -> BTreeSet<i64> {
    let known: BTreeSet<i64> = characters
        .iter()
        .map(|banner| banner.gacha_id)
        .chain(supports.iter().map(|banner| banner.gacha_id))
        .chain(paid.iter().map(|banner| banner.gacha_id))
        .collect();

    let newer = crate::jp_names::gachasAfter(master_gachas, &known);
    let ids = newer.iter().map(|gacha| gacha.gacha_id).collect();
    for gacha in newer {
        let year = gacha
            .start_date
            .with_timezone(&chrono_tz::Asia::Tokyo)
            .year();
        let image = format!("{}.webp", gacha.gacha_id);
        let card_type = if gacha.card_type == 1 {
            "character"
        } else {
            "support"
        };
        let family = if gacha.gacha_id >= 50000 {
            "paid"
        } else {
            card_type
        };
        let image_path = format!("assets/timeline-images/gacha/{family}/{image}");
        match family {
            "character" => characters.push(TimelineCharacterBanner {
                gacha_id: gacha.gacha_id,
                year,
                image,
                image_path,
                start_at: gacha.start_date,
                end_at: gacha.end_date,
                pickup_card_ids: gacha.pickup_card_ids,
            }),
            "support" => supports.push(TimelineSupportBanner {
                gacha_id: gacha.gacha_id,
                year,
                image,
                image_path,
                start_at: gacha.start_date,
                end_at: gacha.end_date,
                pickup_card_ids: gacha.pickup_card_ids,
            }),
            _ => paid.push(TimelinePaidBanner {
                gacha_id: gacha.gacha_id,
                gacha_type: gacha.gacha_type,
                card_type: card_type.to_string(),
                year,
                image,
                image_path,
                start_at: gacha.start_date,
                end_at: gacha.end_date,
                pickup_card_ids: gacha.pickup_card_ids,
            }),
        }
    }
    ids
}

/// Gives each JP banner that lists no pickups the cards JP's master features on it. A select
/// step-up features nothing, so it stays empty.
#[allow(non_snake_case)]
fn fillMasterPickups(
    master_gachas: &[crate::jp_names::JpGacha],
    characters: &mut [TimelineCharacterBanner],
    supports: &mut [TimelineSupportBanner],
    paid: &mut [TimelinePaidBanner],
    additional: &mut [AdditionalGachaBanner],
) {
    let featured: BTreeMap<i64, &[i64]> = master_gachas
        .iter()
        .map(|gacha| (gacha.gacha_id, gacha.featuredCards()))
        .filter(|(_, cards)| !cards.is_empty())
        .collect();
    let fill = |gacha_id: i64, pickups: &mut Vec<i64>| {
        if !pickups.is_empty() {
            return;
        }
        if let Some(cards) = featured.get(&gacha_id) {
            *pickups = cards.to_vec();
        }
    };

    for banner in characters {
        fill(banner.gacha_id, &mut banner.pickup_card_ids);
    }
    for banner in supports {
        fill(banner.gacha_id, &mut banner.pickup_card_ids);
    }
    for banner in paid {
        fill(banner.gacha_id, &mut banner.pickup_card_ids);
    }
    for banner in additional {
        fill(banner.gacha_id, &mut banner.pickup_card_ids);
    }
}

fn load_timeline_story_events(
    jp_connection: Option<&Connection>,
) -> Result<Vec<TimelineStoryEvent>> {
    let raw_events: Vec<RawTimelineStoryEvent> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelineStoryEvents))
            .context("failed to parse store file timeline_story_events.json")?;

    let mut events = raw_events
        .into_iter()
        .map(|event| {
            Ok(TimelineStoryEvent {
                master_event_id: None,
                event_name: event.event_name,
                image: webp_image_reference(&event.image),
                start_at: parse_timeline_date(&event.start_date)?,
                end_at: parse_timeline_date(&event.end_date)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    append_master_story_events(jp_connection, &mut events)?;
    events.sort_by_key(|event| (event.start_at, event.master_event_id));
    Ok(events)
}

fn append_master_story_events(
    jp_connection: Option<&Connection>,
    events: &mut Vec<TimelineStoryEvent>,
) -> Result<()> {
    let Some(connection) = jp_connection else {
        return Ok(());
    };
    if !timeline_table_exists(connection, "story_event_data")? {
        return Ok(());
    }
    let latest_bundled_start = events
        .iter()
        .map(|event| event.start_at)
        .max()
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    let mut statement = connection.prepare(
        r#"
        SELECT story_event_id,
               CASE typeof(start_date)
                 WHEN 'integer' THEN start_date
                 ELSE CAST(strftime('%s', replace(start_date, '/', '-')) AS INTEGER)
               END,
               CASE typeof(end_date)
                 WHEN 'integer' THEN end_date
                 ELSE CAST(strftime('%s', replace(end_date, '/', '-')) AS INTEGER)
               END
        FROM story_event_data
        ORDER BY start_date, story_event_id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (event_id, start, end) = row?;
        let start_at = Utc
            .timestamp_opt(start, 0)
            .single()
            .with_context(|| format!("invalid story_event start timestamp {start}"))?;
        if start_at <= latest_bundled_start {
            continue;
        }
        let end_at = Utc
            .timestamp_opt(end, 0)
            .single()
            .with_context(|| format!("invalid story_event end timestamp {end}"))?;
        events.push(TimelineStoryEvent {
            master_event_id: Some(event_id),
            event_name: format!("Story Event #{event_id}"),
            image: String::new(),
            start_at,
            end_at,
        });
    }
    Ok(())
}

fn load_timeline_champions_meetings() -> Result<Vec<TimelineChampionsMeeting>> {
    let raw_events: Vec<RawTimelineChampionsMeeting> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelineChampionsMeeting))
            .context("failed to parse store file timeline_champions_meeting.json")?;
    let mut events = raw_events
        .into_iter()
        .map(|event| {
            Ok(TimelineChampionsMeeting {
                index: 0,
                name: event.name,
                start_at: parse_timeline_date(&event.start_date)?,
                schedule_days: event.schedule_days,
                track: event.track,
                distance: event.distance,
                conditions: event.conditions,
                image_url: None,
                image_path: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    events.sort_by_key(|event| (event.start_at, event.name.clone()));
    for (index, event) in events.iter_mut().enumerate() {
        event.index = index;
    }

    Ok(events)
}

fn merge_champions_meeting_news(
    bundled: &mut [TimelineChampionsMeeting],
    news_events: &mut Vec<NewsTimelineEvent>,
) {
    news_events.retain(|news| {
        if news.kind != NewsTimelineKind::ChampionsMeeting {
            return true;
        }
        let Some(existing) = bundled
            .iter_mut()
            .min_by_key(|event| (event.start_at - news.start_at).num_seconds().abs())
        else {
            return true;
        };
        if (existing.start_at - news.start_at).num_days().abs() > 2 {
            return true;
        }
        if existing.image_url.is_none() {
            existing.image_url = news.image_url.clone();
            existing.image_path = news.image_url.as_ref().map(|_| news_event_asset_path(news));
        }
        false
    });
}

fn merge_campaign_news(
    campaigns: &mut [TimelineCampaign],
    news_campaigns: &[CampaignTimelineMetadata],
) -> BTreeSet<i64> {
    let mut matched = BTreeSet::new();
    for campaign in campaigns {
        let jp_day = normalize_to_midnight_utc(campaign.start_at);
        let family = campaign.title.as_deref().and_then(campaign_link_family);
        let Some(news) = news_campaigns
            .iter()
            .filter(|news| normalize_to_midnight_utc(news.start_at) == jp_day)
            .filter(|news| {
                campaign.title.is_none()
                    || family
                        .is_some_and(|family| campaign_link_family(&news.title) == Some(family))
            })
            .max_by_key(|news| campaign_news_priority(&news.title))
        else {
            continue;
        };
        matched.insert(news.source_post_id);
        campaign.source_post_id = Some(news.source_post_id);
        if campaign.title.is_none() {
            campaign.title = Some(news.title.clone());
        }
        if campaign.description.is_none() {
            campaign.description = news.description.clone();
        }
        if let Some(image_url) = news.image_url.clone() {
            campaign.image_url = Some(image_url);
            campaign.image_path = Some(format!(
                "assets/timeline-images/events/campaign/{}.webp",
                news.source_post_id
            ));
        }
    }
    matched
}

fn include_jp_campaign(
    campaign: &CampaignTimelineMetadata,
    confirmed_dates: &ConfirmedDateLookup,
) -> bool {
    if confirmed_dates
        .global_news
        .contains_key(&campaign.source_post_id)
    {
        return true;
    }
    let title = campaign.title.to_lowercase();
    let is_umayuru = ["umayuru", "uma-yuru", "uma yuru"]
        .iter()
        .any(|name| title.contains(name));
    is_umayuru
        || !(title.contains("collab")
            || title.contains(" x ")
            || title.contains(" | ")
            || title.contains('×'))
}

fn append_unmatched_campaign_news(
    events: &mut Vec<NewsTimelineEvent>,
    campaigns: &[CampaignTimelineMetadata],
    matched: &BTreeSet<i64>,
) {
    let represented = events
        .iter()
        .map(|event| event.source_post_id)
        .collect::<BTreeSet<_>>();
    events.extend(
        campaigns
            .iter()
            .filter(|campaign| campaign.image_url.is_some())
            .filter(|campaign| !matched.contains(&campaign.source_post_id))
            .filter(|campaign| !represented.contains(&campaign.source_post_id))
            .map(|campaign| NewsTimelineEvent {
                key: format!("campaign-{}", campaign.source_post_id),
                kind: NewsTimelineKind::Campaign,
                title: campaign.title.clone(),
                start_at: campaign.start_at,
                // ponytail: news has no normalized end field; parse article ranges if 14 days proves inaccurate.
                end_at: campaign.start_at + Duration::days(14),
                image_url: campaign.image_url.clone(),
                description: campaign.description.clone(),
                source_post_id: campaign.source_post_id,
            }),
    );
}

fn campaign_news_priority(title: &str) -> (u8, usize) {
    let title = title.to_lowercase();
    let priority = if title.contains("anniversary") {
        4
    } else if title.contains("gi campaign") || title.contains("g1 campaign") {
        3
    } else if title.contains("scenario") {
        2
    } else {
        1
    };
    (priority, title.len())
}

fn merge_legend_race_news(
    races: &mut [TimelineLegendRace],
    news_races: &[LegendRaceTimelineMetadata],
) {
    for race in races {
        let jp_day = normalize_to_midnight_utc(race.start_at);
        if let Some(news) = news_races
            .iter()
            .filter(|news| normalize_to_midnight_utc(news.start_at) == jp_day)
            .max_by_key(|news| news.source_post_id)
        {
            race.image_url = Some(news.image_url.clone());
            race.image_path = Some(format!(
                "assets/timeline-images/events/legend-race/{}.webp",
                news.source_post_id
            ));
            race.source_post_id = Some(news.source_post_id);
        } else {
            race.image_url = Some(LEGEND_RACE_FALLBACK_IMAGE_URL.to_string());
            race.image_path = Some(LEGEND_RACE_FALLBACK_IMAGE_PATH.to_string());
        }
    }
}

fn load_timeline_legend_races(
    jp_connection: Option<&Connection>,
) -> Result<Vec<TimelineLegendRace>> {
    let raw_events: Vec<RawTimelineLegendRace> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelineLegendRaces))
            .context("failed to parse store file timeline_legend_races.json")?;
    let mut events = raw_events
        .into_iter()
        .map(|event| {
            let bosses = event
                .bosses
                .unwrap_or_default()
                .into_iter()
                .filter_map(|boss| {
                    let image = boss.image?;
                    let card_id = legend_boss_card_id(&image);
                    Some(TimelineLegendBoss {
                        name: boss.name.unwrap_or_else(|| {
                            card_id
                                .map(|id| format!("Character {id}"))
                                .unwrap_or_else(|| "Unknown character".to_string())
                        }),
                        image: webp_image_reference(&image),
                        card_id,
                    })
                })
                .collect::<Vec<_>>();

            Ok(TimelineLegendRace {
                index: 0,
                race_name: event.race_name,
                start_at: parse_timeline_date(&event.start_date)?,
                end_at: parse_timeline_date(&event.end_date)?,
                course: event.course,
                bosses,
                image_url: None,
                image_path: None,
                source_post_id: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    if let Some(jp_connection) = jp_connection {
        append_master_legend_races(jp_connection, &mut events)?;
    }

    events.sort_by_key(|event| (event.start_at, event.race_name.clone()));
    for (index, event) in events.iter_mut().enumerate() {
        event.index = index;
    }

    Ok(events)
}

fn append_master_legend_races(
    connection: &Connection,
    events: &mut Vec<TimelineLegendRace>,
) -> Result<()> {
    for table in [
        "legend_race",
        "race_instance",
        "race",
        "race_course_set",
        "text_data",
    ] {
        if !timeline_table_exists(connection, table)? {
            return Ok(());
        }
    }

    let Some(latest_bundled_day) = events
        .iter()
        .map(|event| normalize_to_midnight_utc(event.start_at))
        .max()
    else {
        return Ok(());
    };
    let character_names = common::read_character_names()?;
    let mut statement = connection.prepare(
        r#"
        SELECT legend.race_instance_id,
               legend.image_id,
               legend.start_date,
               legend.end_date,
               course.distance,
               course.ground,
               race_name.text
        FROM legend_race AS legend
        JOIN race_instance AS instance
          ON instance.id = legend.race_instance_id
        JOIN race
          ON race.id = instance.race_id
        JOIN race_course_set AS course
          ON course.id = race.course_set
        LEFT JOIN text_data AS race_name
          ON race_name.category = 28
         AND race_name."index" = legend.race_instance_id
        ORDER BY legend.start_date, legend.id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, Option<String>>(6)?,
        ))
    })?;

    let mut master_events = BTreeMap::<i64, TimelineLegendRace>::new();
    for row in rows {
        let (race_instance_id, image_id, start, end, distance, ground, race_name) = row?;
        let start_at = master_timestamp(start)?;
        let end_at = master_timestamp(end)?;
        let event_key = race_instance_id / 10;
        let card_id = normalize_master_legend_card_id(image_id);
        let boss = TimelineLegendBoss {
            name: bundled_legend_boss_name(&character_names, card_id),
            image: format!("chara_stand_{card_id}.webp"),
            card_id: Some(card_id),
        };

        match master_events.entry(event_key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(TimelineLegendRace {
                    index: 0,
                    race_name: master_legend_race_title(race_name.as_deref(), event_key),
                    start_at,
                    end_at,
                    course: Some(master_legend_course(distance, ground)),
                    bosses: vec![boss],
                    image_url: None,
                    image_path: None,
                    source_post_id: None,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let event = entry.get_mut();
                event.start_at = event.start_at.min(start_at);
                event.end_at = event.end_at.max(end_at);
                if !event
                    .bosses
                    .iter()
                    .any(|existing| existing.card_id == boss.card_id)
                {
                    event.bosses.push(boss);
                }
            }
        }
    }

    events.extend(
        master_events
            .into_values()
            .filter(|event| normalize_to_midnight_utc(event.start_at) > latest_bundled_day),
    );
    Ok(())
}

fn timeline_table_exists(connection: &Connection, table: &str) -> Result<bool> {
    let count = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(count > 0)
}

pub(crate) fn master_timestamp(timestamp: i64) -> Result<DateTime<Utc>> {
    Utc.timestamp_opt(timestamp, 0)
        .single()
        .with_context(|| format!("invalid master timestamp {timestamp}"))
}

fn normalize_master_legend_card_id(image_id: i64) -> i64 {
    if image_id >= 10_000_000 {
        image_id / 100
    } else {
        image_id
    }
}

fn bundled_legend_boss_name(character_names: &serde_json::Value, card_id: i64) -> String {
    let chara_id = card_id / 100;
    let skin_id = format!("{:02}", card_id % 100);
    let Some(entry) = character_names.get(chara_id.to_string()) else {
        return format!("Character {card_id}");
    };
    let Some(name) = entry.get("name").and_then(serde_json::Value::as_str) else {
        return format!("Character {card_id}");
    };
    entry
        .get("skins")
        .and_then(|skins| skins.get(&skin_id))
        .and_then(serde_json::Value::as_str)
        .map(|skin| format!("{name} ({skin})"))
        .unwrap_or_else(|| name.to_string())
}

fn master_legend_race_title(jp_title: Option<&str>, event_key: i64) -> String {
    let raw_title = jp_title.unwrap_or_default().trim();
    let jp_title = raw_title
        .strip_suffix(" HARD")
        .or_else(|| raw_title.strip_suffix("（HARD）"))
        .or_else(|| raw_title.strip_suffix("(HARD)"))
        .unwrap_or(raw_title);
    let race_name = match jp_title {
        "東京優駿（日本ダービー）" | "日本ダービー" => {
            "Tokyo Yushun (Japan Derby)"
        }
        "安田記念" => "Yasuda Kinen",
        "宝塚記念" => "Takarazuka Kinen",
        "帝王賞" => "Teio Sho",
        "スプリンターズステークス" | "スプリンターズS" => "Sprinters Stakes",
        "菊花賞" => "Kikka Sho",
        "ジャパンカップ" | "ジャパンC" => "Japan Cup",
        "有馬記念" => "Arima Kinen",
        "アメリカJCC" => "American JCC",
        "大阪杯" => "Osaka Hai",
        "桜花賞" => "Oka Sho",
        "皐月賞" => "Satsuki Sho",
        "天皇賞（春）" => "Tenno Sho (Spring)",
        "秋華賞" => "Shuuka Sho",
        "朝日杯フューチュリティステークス" | "朝日杯FS" => {
            "Asahi Hai Futurity Stakes"
        }
        "フェブラリーステークス" | "フェブラリーS" => "February Stakes",
        title if !title.is_empty() => title,
        _ => return format!("Legend Race {event_key}"),
    };
    format!("{race_name} Legend Race")
}

fn master_legend_course(distance: i64, ground: i64) -> String {
    let distance_type = match distance {
        ..=1_400 => "Short",
        1_401..=1_800 => "Mile",
        1_801..=2_400 => "Medium",
        _ => "Long",
    };
    let ground = match ground {
        1 => "Turf",
        2 => "Dirt",
        _ => "Unknown",
    };
    format!("{distance}m - {distance_type} - {ground}")
}

fn load_timeline_campaigns(connection: &Connection) -> Result<Vec<TimelineCampaign>> {
    let raw_campaigns: Vec<RawTimelineCampaign> =
        serde_json::from_slice(&store::bytes(StoreFile::TimelineCampaigns))
            .context("failed to parse store file timeline_campaigns.json")?;

    let mut campaigns = raw_campaigns
        .into_iter()
        .filter(|campaign| {
            !crate::generators::planner::is_permanent_mission_end_date(&campaign.end_date)
        })
        .map(|campaign| {
            let standardized_jp_title = campaign
                .jp_title
                .as_deref()
                .and_then(standardized_jp_mission_title);
            Ok(TimelineCampaign {
                campaign_id: campaign.campaign_id,
                global_mission_event_id: None,
                jp_mission_event_id: campaign.jp_mission_event_id,
                jp_title: campaign.jp_title,
                mission_fingerprint: campaign.mission_fingerprint,
                image: webp_image_reference(&campaign.image),
                start_at: parse_timeline_date(&campaign.start_date)?,
                end_at: parse_timeline_date(&campaign.end_date)?,
                title: campaign.title.or(standardized_jp_title),
                description: None,
                image_url: None,
                image_path: None,
                confirmed_global_start: None,
                confirmed_global_end: None,
                source_post_id: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    merge_global_mission_campaigns(connection, &mut campaigns)?;
    Ok(campaigns)
}

fn standardized_jp_mission_title(title: &str) -> Option<String> {
    let (season, remainder) = if let Some(remainder) = title.strip_prefix("春のGⅠ記念ミッション ")
    {
        (Some("Spring"), remainder)
    } else if let Some(remainder) = title.strip_prefix("秋のGⅠ記念ミッション ") {
        (Some("Fall"), remainder)
    } else if let Some(remainder) = title.strip_prefix("GⅠ記念ミッション ") {
        (None, remainder)
    } else {
        return None;
    };

    let (part, race) = if let Some(race) = remainder.strip_prefix("第1弾 ") {
        (Some(1), race)
    } else if let Some(race) = remainder.strip_prefix("第2弾 ") {
        (Some(2), race)
    } else if let Some(race) = remainder.strip_prefix("第3弾 ") {
        (Some(3), race)
    } else {
        (None, remainder)
    };
    let race = match race {
        "フェブラリーS" | "フェブラリーステークス" => "February Stakes",
        "川崎記念" => "Kawasaki Kinen",
        "帝王賞" => "Teio Sho",
        "ジャパンダートダービー" | "JDダービー" => "Japan Dirt Derby",
        "高松宮記念" => "Takamatsunomiya Kinen",
        "大阪杯" => "Osaka Hai",
        "桜花賞" => "Oka Sho",
        "皐月賞" => "Satsuki Sho",
        "天皇賞（春）" => "Tenno Sho (Spring)",
        "NHKマイルC" | "NHKマイルカップ" => "NHK Mile Cup",
        "かしわ記念" => "Kashiwa Kinen",
        "ヴィクトリアマイル" => "Victoria Mile",
        "オークス" => "Japanese Oaks",
        "日本ダービー" => "Japanese Derby",
        "安田記念" => "Yasuda Kinen",
        "宝塚記念" => "Takarazuka Kinen",
        "スプリンターズS" => "Sprinters Stakes",
        "マイルCS南部杯" => "M.C. Nambu Hai",
        "秋華賞" => "Shuka Sho",
        "菊花賞" => "Kikuka Sho",
        "JBC2022" | "JBC2023" | "JBC2024" | "JBC2025" => "JBC Series",
        "天皇賞（秋）" => "Tenno Sho (Autumn)",
        "エリザベス女王杯" => "Queen Elizabeth II Cup",
        "マイルCS" => "Mile Championship",
        "ジャパンC" | "ジャパンカップ" => "Japan Cup",
        "チャンピオンズC" => "Champions Cup",
        "阪神JF" | "阪神ジュベナイルF" => "Hanshin Juvenile Fillies",
        "朝日杯FS" => "Asahi Hai Futurity Stakes",
        "有馬記念" => "Arima Kinen",
        "ホープフルS" => "Hopeful Stakes",
        "全日本ジュニア優駿" => "Zen-Nippon Junior Yushun",
        "東京大賞典" => "Tokyo Daishoten",
        _ => return None,
    };

    match (season, part) {
        (Some(season), Some(part)) => Some(format!(
            "{season} G1 Celebration Missions, Part {part}: {race}"
        )),
        _ => Some(format!("G1 Celebration Missions: {race}")),
    }
}

fn merge_global_mission_campaigns(
    connection: &Connection,
    campaigns: &mut [TimelineCampaign],
) -> Result<()> {
    let global_campaigns = load_global_mission_campaigns(connection)?;
    let mut by_fingerprint: BTreeMap<&str, Vec<&GlobalMissionCampaign>> = BTreeMap::new();
    let mut by_event_id = BTreeMap::new();
    let mut jp_fingerprint_counts = BTreeMap::<String, usize>::new();
    let jp_event_ids = campaigns
        .iter()
        .filter_map(|campaign| campaign.jp_mission_event_id)
        .collect::<BTreeSet<_>>();
    for campaign in campaigns.iter() {
        if let Some(fingerprint) = &campaign.mission_fingerprint {
            *jp_fingerprint_counts
                .entry(fingerprint.clone())
                .or_default() += 1;
        }
    }
    for campaign in &global_campaigns {
        by_fingerprint
            .entry(&campaign.fingerprint)
            .or_default()
            .push(campaign);
        by_event_id.insert(campaign.event_id, campaign);
    }

    for campaign in campaigns {
        // Annual missions reuse their contents. Content matching is safe only
        // when unique in both regions, and must not steal an explicit ID match.
        let matched = campaign
            .jp_mission_event_id
            .and_then(|event_id| by_event_id.get(&event_id).copied())
            .or_else(|| {
                campaign
                    .mission_fingerprint
                    .as_deref()
                    .filter(|fingerprint| jp_fingerprint_counts.get(*fingerprint) == Some(&1))
                    .and_then(|fingerprint| by_fingerprint.get(fingerprint))
                    .filter(|matches| matches.len() == 1)
                    .and_then(|matches| matches.first().copied())
                    .filter(|global| !jp_event_ids.contains(&global.event_id))
            });
        let Some(global) = matched else {
            continue;
        };
        campaign.title = campaign
            .jp_title
            .as_deref()
            .and_then(standardized_jp_mission_title)
            .or_else(|| Some(global.title.clone()));
        if global.start_at >= global_timeline_start_date() {
            campaign.global_mission_event_id = Some(global.event_id);
            campaign.confirmed_global_start = Some(global.start_at);
            campaign.confirmed_global_end = Some(global.end_at);
        }
        campaign.description = Some(format!(
            "{} limited-time mission{}",
            global.mission_count,
            if global.mission_count == 1 { "" } else { "s" }
        ));
    }
    Ok(())
}

fn load_global_mission_campaigns(connection: &Connection) -> Result<Vec<GlobalMissionCampaign>> {
    type MissionSignature = [i64; 9];
    #[derive(Default)]
    struct Accumulator {
        title: String,
        start_at: Option<DateTime<Utc>>,
        end_at: Option<DateTime<Utc>>,
        signatures: BTreeMap<MissionSignature, usize>,
    }

    let mut statement = connection.prepare(
        r#"
        SELECT mission.event_id,
               mission.condition_type,
               mission.condition_value_1,
               mission.condition_value_2,
               mission.condition_value_3,
               mission.condition_value_4,
               mission.condition_num,
               mission.item_category,
               mission.item_id,
               mission.item_num,
               mission.start_date,
               mission.end_date,
               COALESCE(title.text, '')
        FROM mission_data AS mission
        LEFT JOIN text_data AS title
          ON title.category = 187
         AND title."index" = mission.event_id
        WHERE mission.mission_type = 4
          AND mission.event_id > 0
        ORDER BY mission.event_id, mission.id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            [
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
            ],
            row.get::<_, String>(10)?,
            row.get::<_, String>(11)?,
            row.get::<_, String>(12)?,
        ))
    })?;

    let mut grouped: BTreeMap<i64, Accumulator> = BTreeMap::new();
    for row in rows {
        let (event_id, signature, start_date, end_date, title) = row?;
        let group = grouped.entry(event_id).or_default();
        group.title = title.replace("\\n", " ");
        let start_at = parse_master_utc_date(&start_date)?;
        let end_at = parse_master_utc_date(&end_date)?;
        group.start_at = Some(
            group
                .start_at
                .map_or(start_at, |current| current.min(start_at)),
        );
        group.end_at = Some(group.end_at.map_or(end_at, |current| current.max(end_at)));
        *group.signatures.entry(signature).or_default() += 1;
    }

    grouped
        .into_iter()
        .map(|(event_id, group)| {
            let mission_count = group.signatures.values().sum();
            Ok(GlobalMissionCampaign {
                event_id,
                title: if group.title.trim().is_empty() {
                    "Limited-Time Missions".to_string()
                } else {
                    group.title.trim().to_string()
                },
                start_at: group
                    .start_at
                    .context("global mission campaign is missing a start date")?,
                end_at: group
                    .end_at
                    .context("global mission campaign is missing an end date")?,
                mission_count,
                fingerprint: mission_signature_fingerprint(&group.signatures),
            })
        })
        .collect()
}

fn mission_signature_fingerprint(signatures: &BTreeMap<[i64; 9], usize>) -> String {
    let mut hasher = Sha256::new();
    let mut first = true;
    for (signature, count) in signatures {
        let line = signature
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        for _ in 0..*count {
            if !first {
                hasher.update(b"\n");
            }
            first = false;
            hasher.update(line.as_bytes());
        }
    }
    hex::encode(hasher.finalize())
}

fn parse_timeline_date(value: &str) -> Result<DateTime<Utc>> {
    if value.contains('T') {
        if let Ok(date_time) = DateTime::parse_from_rfc3339(value) {
            return Ok(date_time.with_timezone(&Utc));
        }

        let naive = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S")
            .with_context(|| format!("failed to parse ISO timeline date {value}"))?;
        return Ok(Utc.from_utc_datetime(&naive));
    }

    parse_display_date(value)
}

fn parse_display_date(value: &str) -> Result<DateTime<Utc>> {
    let (date_part, time_part) = value
        .split_once(',')
        .with_context(|| format!("timeline date must contain comma: {value}"))?;
    let mut date_tokens = date_part.split_whitespace();
    let day = date_tokens
        .next()
        .with_context(|| format!("timeline date missing day: {value}"))?
        .parse::<u32>()
        .with_context(|| format!("timeline date has invalid day: {value}"))?;
    let month = month_number(
        date_tokens
            .next()
            .with_context(|| format!("timeline date missing month: {value}"))?,
    )
    .with_context(|| format!("timeline date has invalid month: {value}"))?;
    let year = date_tokens
        .next()
        .with_context(|| format!("timeline date missing year: {value}"))?
        .parse::<i32>()
        .with_context(|| format!("timeline date has invalid year: {value}"))?;
    let (hour, minute) = time_part
        .trim()
        .split_once(':')
        .with_context(|| format!("timeline date has invalid time: {value}"))?;
    let hour = hour
        .parse::<u32>()
        .with_context(|| format!("timeline date has invalid hour: {value}"))?;
    let minute = minute
        .parse::<u32>()
        .with_context(|| format!("timeline date has invalid minute: {value}"))?;
    let naive = NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(hour, minute, 0))
        .with_context(|| format!("timeline date is out of range: {value}"))?;

    match Berlin.from_local_datetime(&naive) {
        LocalResult::Single(date_time) => Ok(date_time.with_timezone(&Utc)),
        LocalResult::Ambiguous(earliest, _) => Ok(earliest.with_timezone(&Utc)),
        LocalResult::None => {
            let adjusted = naive + Duration::hours(1);
            match Berlin.from_local_datetime(&adjusted) {
                LocalResult::Single(date_time) | LocalResult::Ambiguous(date_time, _) => {
                    Ok(date_time.with_timezone(&Utc))
                }
                LocalResult::None => {
                    anyhow::bail!("timeline date falls outside Berlin local time: {value}")
                }
            }
        }
    }
}

fn month_number(month: &str) -> Option<u32> {
    match month {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" | "Sept" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn load_support_card_names(
    connection: &Connection,
    character_names: &BTreeMap<i64, String>,
    card_characters: &BTreeMap<i64, i64>,
) -> Result<BTreeMap<i64, String>> {
    let mut names = load_bundled_support_card_names()?;
    let mut group_card_ids = loadBundledGroupSupportCardIds()?;
    names.extend(load_umapyoi_support_character_names(character_names)?);
    let mut statement = connection.prepare(
        r#"
        SELECT id, chara_id, support_card_type
        FROM support_card_data
        ORDER BY id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;

    for row in rows {
        let (card_id, chara_id, support_card_type) = row?;
        if support_card_type == GROUP_SUPPORT_CARD_TYPE {
            group_card_ids.insert(card_id);
        }
        if let Some(name) = character_names.get(&chara_id) {
            names.insert(card_id, name.clone());
        }
    }

    // JP's master knows the character of the cards no other source names yet.
    for (card_id, chara_id) in card_characters {
        if let Some(name) = character_names.get(chara_id) {
            names.entry(*card_id).or_insert_with(|| name.clone());
        }
    }

    // Group support cards carry their own group name in text_data category 77
    // (e.g. "Progenitors and Guides", "Team Sirius") rather than the representative Uma's name.
    let card_display_names =
        load_text_data_by_category(connection, SUPPORT_CARD_CHARACTER_NAME_CATEGORY)?;
    for card_id in group_card_ids {
        if let Some(group_name) = card_display_names
            .get(&card_id)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            names.insert(card_id, group_name.to_string());
        }
    }

    Ok(names)
}

/// Support card titles without brackets. Translations rank above the Japanese title the news
/// archive falls back to, below every English source.
fn load_support_card_specific_names(
    connection: &Connection,
    jp_names: &crate::jp_names::NameLoc,
) -> Result<BTreeMap<i64, String>> {
    let kind = crate::jp_names::NameKind::SupportTitle;
    let (english, japanese) = load_umapyoi_support_card_names()?;
    let mut names = load_bundled_support_card_specific_names()?;
    names.extend(english);
    for (card_id, name) in jp_names.translations(kind) {
        names
            .entry(card_id)
            .or_insert_with(|| strip_title_brackets(name));
    }
    for (card_id, name) in japanese {
        names.entry(card_id).or_insert(name);
    }
    for (card_id, name) in jp_names.overrides(kind) {
        names.insert(card_id, strip_title_brackets(name));
    }
    for (card_id, name) in load_text_data_by_category(connection, SUPPORT_CARD_NAME_CATEGORY)? {
        names.insert(card_id, strip_title_brackets(&name));
    }
    Ok(names)
}

fn strip_title_brackets(name: &str) -> String {
    name.trim().trim_matches(['[', ']']).trim().to_string()
}

fn load_umapyoi_support_character_names(
    character_names: &BTreeMap<i64, String>,
) -> Result<BTreeMap<i64, String>> {
    let archive: serde_json::Value =
        serde_json::from_slice(&store::bytes(StoreFile::UmapyoiArchive))
            .context("failed to parse umapyoi archive for support character names")?;
    Ok(archive
        .get("supports")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|support| {
            let support_id = support.get("support_id")?.as_i64()?;
            let chara_id = support.get("chara_id")?.as_i64()?;
            character_names
                .get(&chara_id)
                .cloned()
                .map(|name| (support_id, name))
        })
        .collect())
}

/// The news archive's support card titles without brackets: English ones, and the Japanese ones
/// of cards it has no English title for.
fn load_umapyoi_support_card_names() -> Result<(BTreeMap<i64, String>, BTreeMap<i64, String>)> {
    let archive: serde_json::Value =
        serde_json::from_slice(&store::bytes(StoreFile::UmapyoiArchive))
            .context("failed to parse umapyoi archive for support card names")?;
    let mut english = BTreeMap::new();
    let mut japanese = BTreeMap::new();
    let supports = archive
        .get("supports")
        .and_then(serde_json::Value::as_array);
    for support in supports.into_iter().flatten() {
        let Some(support_id) = support
            .get("support_id")
            .and_then(serde_json::Value::as_i64)
        else {
            continue;
        };
        let title = |pointer: &str| {
            support
                .pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .map(strip_title_brackets)
                .filter(|name| !name.is_empty())
        };
        if let Some(name) = title("/raw/title_en") {
            english.insert(support_id, name);
        } else if let Some(name) = title("/title_jp") {
            japanese.insert(support_id, name);
        }
    }
    Ok((english, japanese))
}

fn load_bundled_support_card_names() -> Result<BTreeMap<i64, String>> {
    let raw_entries: Vec<RawSupportCardName> = serde_json::from_slice(&store::bytes(
        StoreFile::SupportCardsDb,
    ))
    .context("failed to parse store file support-cards-db.json for timeline support names")?;

    Ok(raw_entries
        .into_iter()
        .filter_map(|entry| {
            entry
                .id
                .parse::<i64>()
                .ok()
                .map(|card_id| (card_id, entry.name))
        })
        .collect::<BTreeMap<_, _>>())
}

#[allow(non_snake_case)]
fn loadBundledGroupSupportCardIds() -> Result<BTreeSet<i64>> {
    let raw_entries: Vec<RawSupportCardName> = serde_json::from_slice(&store::bytes(
        StoreFile::SupportCardsDb,
    ))
    .context("failed to parse store file support-cards-db.json for group support card ids")?;

    Ok(raw_entries
        .into_iter()
        .filter(|entry| {
            entry
                .card_type
                .as_deref()
                .is_some_and(|card_type| card_type.eq_ignore_ascii_case("group"))
        })
        .filter_map(|entry| entry.id.parse::<i64>().ok())
        .collect())
}

fn load_bundled_support_card_specific_names() -> Result<BTreeMap<i64, String>> {
    let raw_entries: Vec<RawSupportCardName> = serde_json::from_slice(&store::bytes(
        StoreFile::SupportCardsDb,
    ))
    .context("failed to parse store file support-cards-db.json for timeline support card names")?;

    Ok(raw_entries
        .into_iter()
        .filter_map(|entry| {
            let name = entry.support_card_name.or(entry.card_name)?;
            entry.id.parse::<i64>().ok().map(|card_id| (card_id, name))
        })
        .collect::<BTreeMap<_, _>>())
}

fn load_text_data_by_category(
    connection: &Connection,
    category: i64,
) -> Result<BTreeMap<i64, String>> {
    let mut statement = connection.prepare(
        r#"
        SELECT "index", text
        FROM text_data
        WHERE category = ?
        ORDER BY "index"
        "#,
    )?;
    let rows = statement.query_map([category], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;

    rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .map_err(Into::into)
}

fn character_name_for_card(card_id: i64, character_names: &BTreeMap<i64, String>) -> String {
    let chara_id = card_id / 100;
    character_names
        .get(&chara_id)
        .cloned()
        .unwrap_or_else(|| format!("Unknown_{}", card_id))
}

fn support_name_for_card(card_id: i64, support_names: &BTreeMap<i64, String>) -> String {
    support_names
        .get(&card_id)
        .cloned()
        .unwrap_or_else(|| format!("Unknown_{}", card_id))
}

fn support_card_specific_name_for_card(
    card_id: i64,
    support_card_names: &BTreeMap<i64, String>,
) -> Option<String> {
    support_card_names.get(&card_id).cloned()
}

fn title_from_names(names: &[String], fallback: &str) -> String {
    match names {
        [] => fallback.to_string(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{} + {} more", first, rest.len()),
    }
}

fn banner_duration_days(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    days_between(start, end)
}

fn calculate_end_date(global_date: DateTime<Utc>, duration_in_days: i64) -> DateTime<Utc> {
    normalize_to_release_hour(global_date + Duration::days(duration_in_days))
}

// A confirmed end date replaces the projected end and the JP duration.
fn event_end_date(
    global_date: DateTime<Utc>,
    duration: i64,
    end_adjustment_days: i64,
    confirmed_end_date: Option<DateTime<Utc>>,
) -> (DateTime<Utc>, i64) {
    match confirmed_end_date {
        Some(end_date) => (end_date, banner_duration_days(global_date, end_date)),
        None => (
            calculate_end_date(global_date, duration + end_adjustment_days),
            duration,
        ),
    }
}

fn normalize_to_midnight_utc(date: DateTime<Utc>) -> DateTime<Utc> {
    utc_date(date.year(), date.month(), date.day(), 0)
}

fn normalize_to_release_hour(date: DateTime<Utc>) -> DateTime<Utc> {
    utc_date(date.year(), date.month(), date.day(), 22)
}

/// The latest month whose character and support banners are all known: the newest month the live
/// Global master confirms a character or support banner in, as Global publishes a full monthly
/// schedule at once and unconfirmed banners cannot land inside that month. Preliminary early-CDN
/// banners do not close a month before official release.
fn latest_closed_global_month(confirmed_dates: &ConfirmedDateLookup) -> Option<(i32, u32)> {
    let latest = confirmed_dates
        .character
        .iter()
        .filter(|(id, _)| !confirmed_dates.preliminary_characters.contains(id))
        .map(|(_, date)| date)
        .chain(
            confirmed_dates
                .support
                .iter()
                .filter(|(id, _)| !confirmed_dates.preliminary_supports.contains(id))
                .map(|(_, date)| date),
        )
        .max()?;
    Some((latest.year(), latest.month()))
}

fn first_release_after_global_month(year: i32, month: u32) -> DateTime<Utc> {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };

    utc_date(next_year, next_month, 1, 22)
}

fn is_berlin_dst(date: DateTime<Utc>) -> bool {
    date.with_timezone(&Berlin).offset().fix().local_minus_utc() == 7200
}

// Global events close at the 22:00 UTC reset. Ends are stored at 22:00 UTC, which Berlin summer
// time already shows as the next day, so only ends that fall in winter time need one more day.
fn reset_end_adjustment(global_date: DateTime<Utc>, duration: i64) -> i64 {
    if is_berlin_dst(calculate_end_date(global_date, duration)) {
        0
    } else {
        1
    }
}

fn days_between(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    (end - start).num_days()
}

fn jp_launch_date() -> DateTime<Utc> {
    utc_date(JP_LAUNCH_YEAR, JP_LAUNCH_MONTH, JP_LAUNCH_DAY, 0)
}

fn global_launch_date() -> DateTime<Utc> {
    utc_date(
        GLOBAL_LAUNCH_YEAR,
        GLOBAL_LAUNCH_MONTH,
        GLOBAL_LAUNCH_DAY,
        0,
    )
}

fn global_timeline_start_date() -> DateTime<Utc> {
    utc_date(
        GLOBAL_LAUNCH_YEAR,
        GLOBAL_LAUNCH_MONTH,
        GLOBAL_LAUNCH_DAY,
        22,
    )
}

fn utc_date(year: i32, month: u32, day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, 0, 0)
        .single()
        .expect("hard-coded UTC date should be valid")
}

fn clamp_rate(rate: f64) -> f64 {
    rate.clamp(MIN_ACCELERATION_RATE, MAX_ACCELERATION_RATE)
}

fn round_rate(rate: f64) -> f64 {
    (rate * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::{
        align_paid_banners_with_releases, anniversaryDates, annotate_calendar_likelihoods,
        annotate_rerun_banners, append_unmatched_campaign_news, apply_closed_schedule_adjustment,
        apply_family_adjustment, apply_grouped_event_adjustment,
        build_anniversary_schedule_anchors, build_banner_confirmed_anchors,
        build_confirmed_date_lookup, calculate_global_date, calculate_recent_acceleration_rate,
        champions_key, fillMasterPickups, first_release_after_global_month, gacha_type_name,
        globalMasterConfirmations, include_jp_campaign, latest_closed_global_month,
        legend_boss_metadata, load_bundled_support_card_names, load_timeline_campaigns,
        load_timeline_champions_meetings, load_timeline_character_banners,
        load_timeline_legend_races, load_timeline_paid_banners, load_timeline_story_events,
        load_timeline_support_banners, load_umapyoi_support_card_names,
        load_umapyoi_support_character_names, merge_campaign_news, merge_global_mission_campaigns,
        merge_legend_race_news, mission_signature_fingerprint, monotonic_schedule_anchors,
        news_timeline_event, skippedBanners, standardized_jp_mission_title,
        timeline_anniversaries_through, utc_date, BannerTimelineEvent, BannerTimelineEventType,
        CalendarLikelihoodModel, CalibrationAnchor, ConfirmedDateLookup, ConfirmedTimelineKind,
        DatePrediction, FamilyAdjustmentModel, FamilyAdjustmentModels, FamilyAdjustmentSample,
        PredictionInfo, PredictionKind, TimelineCampaign, TimelineChampionsMeeting,
        TimelineCharacterBanner, TimelineLegendRace, TimelinePaidBanner, TimelineStoryEvent,
        TimelineSupportBanner, FALLBACK_ACCELERATION_RATE,
    };
    use crate::generators::banners::{CharacterBanner, SupportBanner};
    use crate::generators::jp_events::{
        campaign_timeline_metadata, timeline_events, LegendRaceTimelineMetadata, NewsTimelineEvent,
        NewsTimelineKind,
    };
    use crate::generators::planner::GlobalNewsTimelineMetadata;
    use chrono::Duration;
    use rusqlite::Connection;
    use std::collections::{BTreeMap, BTreeSet};

    fn mission_connection() -> Connection {
        let connection = Connection::open_in_memory().expect("in-memory database should open");
        connection
            .execute_batch(
                r#"
                CREATE TABLE mission_data (
                    id INTEGER, mission_type INTEGER, event_id INTEGER,
                    condition_type INTEGER, condition_value_1 INTEGER,
                    condition_value_2 INTEGER, condition_value_3 INTEGER,
                    condition_value_4 INTEGER, condition_num INTEGER,
                    item_category INTEGER, item_id INTEGER, item_num INTEGER,
                    start_date TEXT, end_date TEXT
                );
                CREATE TABLE text_data (category INTEGER, "index" INTEGER, text TEXT);
                "#,
            )
            .expect("mission test schema should build");
        connection
    }

    #[test]
    fn support_banners_end_with_their_paired_character_banner() {
        let character = test_timeline_character_banner(90002, vec![100101]);
        let support = test_timeline_support_banner(90003, vec![30001]);

        // Winter and Berlin summer time use different end offsets.
        for (global_start, expected_end) in [
            (utc_date(2026, 11, 5, 22), utc_date(2026, 11, 12, 22)),
            (utc_date(2026, 8, 25, 22), utc_date(2026, 8, 31, 22)),
        ] {
            let mut lookup = empty_confirmed_date_lookup();
            lookup.character.insert(90002, global_start);
            lookup.support.insert(90003, global_start);

            let character_event =
                super::character_event(&character, &BTreeMap::new(), &lookup, &[], 1.0);
            let support_event = super::support_event(
                &support,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &lookup,
                &[],
                1.0,
            );
            assert_eq!(character_event.estimated_end_date, expected_end);
            assert_eq!(support_event.estimated_end_date, expected_end);
        }
    }

    #[test]
    fn story_and_champions_ends_match_global_reset_days() {
        crate::store::requireStoreData!();
        let no_adjustments = FamilyAdjustmentModels {
            models: BTreeMap::new(),
        };
        let mut lookup = empty_confirmed_date_lookup();
        for (image, start) in [
            (
                "07_uma_musume_summer_story_banner",
                utc_date(2025, 10, 14, 22),
            ),
            ("09_make_up_in_halloween_banner", utc_date(2025, 11, 24, 22)),
        ] {
            lookup.story.insert(image.to_string(), start);
        }
        lookup
            .champions
            .insert(champions_key(4), utc_date(2025, 11, 16, 22));
        lookup
            .champions
            .insert(champions_key(14), utc_date(2026, 6, 21, 22));

        // Without a Global end, the projection lands on Global's reset days: the summer story
        // event ends after the October clock change.
        let stories = load_timeline_story_events(None).expect("story timeline data should parse");
        for (image, expected_end) in [
            (
                "07_uma_musume_summer_story_banner.webp",
                utc_date(2025, 10, 27, 22),
            ),
            (
                "09_make_up_in_halloween_banner.webp",
                utc_date(2025, 12, 6, 22),
            ),
        ] {
            let story = stories.iter().find(|event| event.image == image).unwrap();
            let event = super::story_event(story, &lookup, &[], &no_adjustments, 1.0);
            assert_eq!(event.estimated_end_date, expected_end, "{image}");
        }

        // Champions ends include the signup days before the bundled race window.
        let champions =
            load_timeline_champions_meetings().expect("champions timeline data should parse");
        for (index, expected_end) in [
            (4, utc_date(2025, 11, 26, 22)),
            (14, utc_date(2026, 6, 29, 22)),
        ] {
            let event = super::champions_meeting_event(
                &champions[index],
                &lookup,
                &[],
                &no_adjustments,
                1.0,
            );
            assert_eq!(event.estimated_end_date, expected_end, "champions {index}");
        }
    }

    #[test]
    fn umapyoi_support_fallback_covers_new_jp_ids() {
        crate::store::requireStoreData!();
        let character_names = BTreeMap::from([
            (1058, "Meisho Doto".to_string()),
            (9001, "Tazuna Hayakawa".to_string()),
        ]);
        let names = load_umapyoi_support_character_names(&character_names)
            .expect("umapyoi support character names should parse");
        let (english, japanese) =
            load_umapyoi_support_card_names().expect("umapyoi support card names should parse");
        assert_eq!(names.get(&30_304).map(String::as_str), Some("Meisho Doto"));
        assert_eq!(
            names.get(&30_305).map(String::as_str),
            Some("Tazuna Hayakawa")
        );
        let title = english.get(&30_304).or_else(|| japanese.get(&30_304));
        assert!(title.is_some_and(|name| !name.is_empty()));
        assert!(english.keys().all(|id| !japanese.contains_key(id)));
    }

    #[test]
    fn global_support_titles_come_from_the_title_category() {
        crate::store::requireStoreData!();
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE text_data (category INTEGER, "index" INTEGER, text TEXT);
                   INSERT INTO text_data VALUES (76, 30003, '[Global Title]'), (77, 30003, 'Special Week');"#,
            )
            .unwrap();
        let jp_names = crate::jp_names::bundledNames().unwrap();
        let names = super::load_support_card_specific_names(&connection, &jp_names).unwrap();
        assert_eq!(names.get(&30_003).map(String::as_str), Some("Global Title"));
    }

    #[test]
    fn db_banner_confirmations_require_matching_pickup_ids() {
        crate::store::requireStoreData!();
        let matching_character_date = utc_date(2025, 6, 26, 0);
        let matching_support_date = utc_date(2025, 6, 27, 0);

        let lookup = build_confirmed_date_lookup(
            &[
                test_character_banner(90002, matching_character_date, vec![10, 20]),
                test_character_banner(90130, utc_date(2025, 7, 13, 22), vec![100101, 100201]),
            ],
            &[
                test_support_banner(90003, matching_support_date, vec![30, 40]),
                test_support_banner(90131, utc_date(2025, 7, 13, 22), vec![30001, 30002]),
            ],
            &[],
            &[
                test_timeline_character_banner(90002, vec![20, 10]),
                test_timeline_character_banner(90130, vec![104201]),
            ],
            &[
                test_timeline_support_banner(90003, vec![40, 30]),
                test_timeline_support_banner(90131, vec![30119, 30121]),
            ],
            &[],
            &[],
            Vec::new(),
        )
        .expect("test confirmation lookup should build");

        assert_eq!(
            lookup.character.get(&90002).copied(),
            Some(matching_character_date)
        );
        assert_eq!(
            lookup.support.get(&90003).copied(),
            Some(matching_support_date)
        );
        assert!(!lookup.character.contains_key(&90130));
        assert!(!lookup.support.contains_key(&90131));
    }

    /// A master holding the schedules the Global master confirms timeline events from, with
    /// `rows` inserted.
    #[allow(non_snake_case)]
    fn scheduleMaster(rows: &str) -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE champions_schedule (id INTEGER, start_date INTEGER, end_date INTEGER);
                 CREATE TABLE story_event_data (story_event_id INTEGER, start_date INTEGER, ending_date INTEGER);
                 CREATE TABLE legend_race (id INTEGER, group_id INTEGER, start_date INTEGER, end_date INTEGER);
                 CREATE TABLE campaign_walking_data (id INTEGER, campaign_id INTEGER);
                 CREATE TABLE campaign_data (campaign_id INTEGER, start_time INTEGER, end_time INTEGER);
                 {rows}"
            ))
            .unwrap();
        connection
    }

    /// A master timestamp: `hour` UTC on the day, or the second before it as masters end.
    fn at(year: i32, month: u32, day: u32, hour: u32) -> i64 {
        utc_date(year, month, day, hour).timestamp()
    }

    #[allow(non_snake_case)]
    #[test]
    fn globalMasterSchedulesConfirmTheJpEventsOfTheirIds() {
        let jp = scheduleMaster(&format!(
            "INSERT INTO champions_schedule VALUES (7, {}, {});
             INSERT INTO story_event_data VALUES (1009, {}, {}), (1010, {}, {});
             INSERT INTO legend_race VALUES (1, 101406, {}, {}), (2, 100106, {}, {}), (3, 100306, {}, {});
             INSERT INTO campaign_walking_data VALUES (1, 279);
             INSERT INTO campaign_data VALUES (279, {}, {});",
            at(2021, 11, 19, 3),
            at(2021, 11, 29, 3) - 1,
            at(2021, 12, 31, 3),
            at(2022, 1, 11, 3) - 1,
            at(2022, 1, 28, 3),
            at(2022, 2, 8, 3) - 1,
            at(2021, 3, 16, 3),
            at(2021, 3, 18, 20) - 1,
            at(2021, 3, 18, 20),
            at(2021, 3, 21, 20) - 1,
            at(2021, 3, 21, 20),
            at(2021, 3, 24, 20) - 1,
            at(2023, 1, 20, 3),
            at(2023, 1, 30, 3) - 1,
        ));
        // Global did not run group 100306: its row keeps JP's dates. Meeting 8 has no JP row.
        let global = scheduleMaster(&format!(
            "INSERT INTO champions_schedule VALUES (7, {}, {}), (8, {}, {});
             INSERT INTO story_event_data VALUES (1009, {}, {}), (1010, {}, {});
             INSERT INTO legend_race VALUES (1, 101406, {}, {}), (2, 100106, {}, {}), (3, 100306, {}, {});
             INSERT INTO campaign_walking_data VALUES (1, 279);
             INSERT INTO campaign_data VALUES (279, {}, {});",
            at(2025, 12, 28, 22),
            at(2026, 1, 7, 22) - 1,
            at(2026, 1, 19, 22),
            at(2026, 1, 29, 22) - 1,
            at(2026, 1, 29, 22),
            at(2026, 2, 9, 22) - 1,
            at(2026, 2, 18, 22),
            at(2026, 3, 1, 22) - 1,
            at(2025, 7, 6, 22),
            at(2025, 7, 9, 15) - 1,
            at(2025, 7, 9, 15),
            at(2025, 7, 12, 15) - 1,
            at(2021, 3, 21, 20),
            at(2021, 3, 24, 20) - 1,
            at(2026, 11, 5, 22),
            at(2026, 11, 15, 22) - 1,
        ));
        let meeting = TimelineChampionsMeeting {
            index: 6,
            name: "Sagittarius Cup".to_string(),
            start_at: utc_date(2021, 11, 24, 3),
            schedule_days: 10,
            track: None,
            distance: None,
            conditions: None,
            image_url: None,
            image_path: None,
        };
        let story = |master_event_id, image: &str, start_at| TimelineStoryEvent {
            master_event_id,
            event_name: String::new(),
            image: image.to_string(),
            start_at,
            end_at: start_at + Duration::days(11),
        };
        let race = TimelineLegendRace {
            index: 0,
            race_name: "Satsuki Sho Legend Race".to_string(),
            start_at: utc_date(2021, 3, 16, 3),
            end_at: utc_date(2021, 3, 24, 20),
            course: None,
            bosses: Vec::new(),
            image_url: None,
            image_path: None,
            source_post_id: None,
        };
        let walk = NewsTimelineEvent {
            key: "uma-sanpo-2023-01-20".to_string(),
            kind: NewsTimelineKind::UmaSanpo,
            title: "Uma Sanpo".to_string(),
            start_at: utc_date(2023, 1, 20, 3),
            end_at: utc_date(2023, 1, 30, 3),
            image_url: None,
            description: None,
            source_post_id: 1,
        };

        let dates = globalMasterConfirmations(
            &global,
            &jp,
            &[meeting],
            &[
                story(None, "12_karuta_banner.png", utc_date(2021, 12, 31, 3)),
                // The JP master lists this one itself, so the Global master does not confirm it.
                story(Some(1010), "01_listed_banner.png", utc_date(2022, 1, 28, 3)),
            ],
            &[race],
            &[walk],
        )
        .unwrap();
        let dates = dates
            .iter()
            .map(|date| {
                (
                    date.kind,
                    date.key.as_str(),
                    date.global_date,
                    date.global_end_date,
                )
            })
            .collect::<Vec<_>>();

        let day = utc_date;
        assert_eq!(
            dates,
            [
                (
                    ConfirmedTimelineKind::Champions,
                    "champions_meeting_6",
                    day(2025, 12, 28, 22),
                    day(2026, 1, 7, 22)
                ),
                (
                    ConfirmedTimelineKind::Story,
                    "12_karuta_banner",
                    day(2026, 1, 29, 22),
                    day(2026, 2, 9, 22)
                ),
                (
                    ConfirmedTimelineKind::Legend,
                    "legend_race_0",
                    day(2025, 7, 6, 22),
                    day(2025, 7, 12, 15)
                ),
                (
                    ConfirmedTimelineKind::Campaign,
                    "uma-sanpo-2023-01-20",
                    day(2026, 11, 5, 22),
                    day(2026, 11, 15, 22)
                ),
            ]
        );
    }

    #[allow(non_snake_case)]
    #[test]
    fn globalMasterConfirmsNothingWithoutItsSchedules() {
        let empty = Connection::open_in_memory().unwrap();
        let dates = globalMasterConfirmations(&empty, &empty, &[], &[], &[], &[]).unwrap();
        assert!(dates.is_empty());
    }

    #[allow(non_snake_case)]
    #[test]
    fn anniversariesStartWithTheirFirstCampaignOnGlobal() {
        let campaign = |campaign_id, title: &str, start_at| TimelineCampaign {
            campaign_id,
            global_mission_event_id: None,
            jp_mission_event_id: None,
            jp_title: None,
            mission_fingerprint: None,
            image: format!("{campaign_id}.webp"),
            start_at,
            end_at: start_at + Duration::days(14),
            title: Some(title.to_string()),
            description: None,
            image_url: None,
            image_path: None,
            confirmed_global_start: None,
            confirmed_global_end: None,
            source_post_id: None,
        };
        // JP dates the anniversaries 2021-08-24, 2022-02-24, 2022-08-24 and 2023-02-24.
        let campaigns = [
            // Inside the half anniversary's window, but not an anniversary campaign.
            campaign(80, "Summer Missions", utc_date(2021, 8, 11, 3)),
            campaign(
                100,
                "Half Anniversary Missions Part 1",
                utc_date(2021, 8, 16, 3),
            ),
            campaign(
                101,
                "Half Anniversary Missions Part 2",
                utc_date(2021, 8, 24, 3),
            ),
            // Fourteen days before the first anniversary is outside its window.
            campaign(136, "1st Anniversary Countdown", utc_date(2022, 2, 10, 3)),
            campaign(
                137,
                "1st Anniversary Missions Part 1",
                utc_date(2022, 2, 14, 3),
            ),
            campaign(
                217,
                "1.5-Year Anniversary Missions",
                utc_date(2022, 8, 16, 3),
            ),
            campaign(301, "2nd Anniversary Missions", utc_date(2023, 2, 14, 3)),
        ];
        // Global's 217 row keeps JP's date: Global has not run it. It has no 301 row.
        let global = scheduleMaster(&format!(
            "INSERT INTO campaign_data VALUES (80, {}, {}), (100, {}, {}), (101, {}, {}),
             (136, {}, {}), (137, {}, {}), (217, {}, {});",
            at(2025, 10, 21, 22),
            at(2025, 10, 30, 22) - 1,
            at(2025, 10, 26, 22),
            at(2025, 12, 10, 15) - 1,
            at(2025, 11, 3, 22),
            at(2025, 12, 10, 15) - 1,
            at(2026, 2, 25, 22),
            at(2026, 3, 2, 22) - 1,
            at(2026, 3, 2, 22),
            at(2026, 4, 15, 15) - 1,
            at(2022, 8, 16, 3),
            at(2022, 9, 29, 20) - 1,
        ));

        assert_eq!(
            anniversaryDates(&global, &campaigns).unwrap(),
            BTreeMap::from([
                (1, utc_date(2025, 10, 26, 22)),
                (2, utc_date(2026, 3, 2, 22)),
            ])
        );
        let empty = Connection::open_in_memory().unwrap();
        assert!(anniversaryDates(&empty, &campaigns).unwrap().is_empty());
    }

    #[allow(non_snake_case)]
    #[test]
    fn bannersAreSkippedOnceGlobalConfirmsOneAMonthLaterInJp() {
        let confirmed = BTreeMap::from([
            (1, utc_date(2025, 7, 1, 22)),
            (3, utc_date(2025, 7, 20, 22)),
        ]);
        let releases = [
            (1, utc_date(2022, 1, 1, 3)),
            (2, utc_date(2022, 1, 10, 3)),
            // Exactly the margin before the newest confirmed banner.
            (5, utc_date(2022, 1, 11, 3)),
            // A neighbour Global may have swapped with the confirmed banner stays.
            (4, utc_date(2022, 1, 20, 3)),
            (3, utc_date(2022, 2, 10, 3)),
            (6, utc_date(2022, 3, 1, 3)),
        ];

        assert_eq!(
            skippedBanners(&releases, &confirmed),
            BTreeSet::from([2, 5])
        );
        assert!(skippedBanners(&releases, &BTreeMap::new()).is_empty());
    }

    #[allow(non_snake_case)]
    #[test]
    fn bannerMonthsCloseForConfirmedCharacterAndSupportMonths() {
        let mut lookup = empty_confirmed_date_lookup();
        assert_eq!(latest_closed_global_month(&lookup), None);

        // Only live confirmed character and support banners close their month.
        lookup.character.insert(30140, utc_date(2026, 10, 24, 22));
        lookup.support.insert(30149, utc_date(2026, 11, 21, 22));
        lookup.paid.insert(50015, utc_date(2027, 1, 1, 22));
        lookup
            .story
            .insert("story-banner".to_string(), utc_date(2026, 12, 1, 22));
        lookup.anniversary.insert(4, utc_date(2026, 12, 21, 22));
        assert_eq!(latest_closed_global_month(&lookup), Some((2026, 11)));
        assert_eq!(
            first_release_after_global_month(2026, 11),
            utc_date(2026, 12, 1, 22)
        );

        lookup.support.insert(30151, utc_date(2027, 1, 5, 22));
        assert_eq!(latest_closed_global_month(&lookup), Some((2027, 1)));
    }

    #[test]
    fn bundled_timeline_image_references_emit_webp() {
        crate::store::requireStoreData!();
        for banner in
            load_timeline_character_banners().expect("character timeline data should parse")
        {
            assert_webp_reference(&banner.image);
            assert_webp_reference(&banner.image_path);
        }

        for banner in load_timeline_support_banners().expect("support timeline data should parse") {
            assert_webp_reference(&banner.image);
        }

        for banner in load_timeline_paid_banners().expect("paid timeline data should parse") {
            assert_webp_reference(&banner.image);
        }

        for event in load_timeline_story_events(None).expect("story timeline data should parse") {
            assert_webp_reference(&event.image);
        }

        let legend_events =
            load_timeline_legend_races(None).expect("legend timeline data should parse");
        let (first_names, first_card_ids, _) = legend_boss_metadata(&legend_events[0]);
        assert_eq!(
            first_names,
            [
                "El Condor Pasa (Original)",
                "Special Week (Original)",
                "Symboli Rudolf (Original)"
            ]
        );
        assert_eq!(first_card_ids, [101401, 100101, 101701]);
        for event in legend_events {
            let (names, card_ids, images) = legend_boss_metadata(&event);
            assert_eq!(names.len(), event.bosses.len());
            assert_eq!(card_ids.len(), event.bosses.len());
            assert_eq!(images.len(), event.bosses.len());
            assert!(names.iter().all(|name| !name.trim().is_empty()));
            for boss in event.bosses {
                assert_webp_reference(&boss.image);
            }
        }

        let connection = mission_connection();
        for campaign in
            load_timeline_campaigns(&connection).expect("campaign timeline data should parse")
        {
            if !campaign.image.is_empty() {
                assert_webp_reference(&campaign.image);
            }
        }
    }

    #[test]
    fn legend_race_news_adds_event_media_without_reusing_boss_portraits() {
        crate::store::requireStoreData!();
        let mut races =
            load_timeline_legend_races(None).expect("legend timeline data should parse");
        let first_start = races[0].start_at;
        let boss_images = races[0]
            .bosses
            .iter()
            .map(|boss| boss.image.clone())
            .collect::<Vec<_>>();
        merge_legend_race_news(
            &mut races,
            &[LegendRaceTimelineMetadata {
                start_at: first_start + Duration::hours(2),
                image_url: "https://example.invalid/Thumbnail/banner_30200295.png".to_string(),
                source_post_id: 2_295,
            }],
        );

        assert_eq!(
            races[0].image_url.as_deref(),
            Some("https://example.invalid/Thumbnail/banner_30200295.png")
        );
        assert_eq!(
            races[0].image_path.as_deref(),
            Some("assets/timeline-images/events/legend-race/2295.webp")
        );
        assert_eq!(races[0].source_post_id, Some(2_295));
        assert_eq!(
            races[0]
                .bosses
                .iter()
                .map(|boss| boss.image.clone())
                .collect::<Vec<_>>(),
            boss_images
        );
        assert!(races.iter().skip(1).all(|race| {
            race.image_url.as_deref() == Some(super::LEGEND_RACE_FALLBACK_IMAGE_URL)
                && race.image_path.as_deref() == Some(super::LEGEND_RACE_FALLBACK_IMAGE_PATH)
        }));
    }

    #[test]
    fn jp_master_extends_story_events_after_bundled_horizon() {
        crate::store::requireStoreData!();
        let connection = Connection::open_in_memory().expect("in-memory database should open");
        connection
            .execute_batch(
                r#"
                CREATE TABLE story_event_data (
                    story_event_id INTEGER,
                    start_date INTEGER,
                    end_date INTEGER
                );
                INSERT INTO story_event_data VALUES
                    (999, 1577836800, 1579046400),
                    (1055, 1785380400, 1786935599);
                "#,
            )
            .expect("story event test schema should build");

        let events = load_timeline_story_events(Some(&connection))
            .expect("JP master story events should load");
        let projected = events
            .iter()
            .find(|event| event.master_event_id == Some(1055))
            .expect("new JP master event should extend the bundled timeline");
        assert_eq!(projected.event_name, "Story Event #1055");
        assert!(projected.image.is_empty());
        assert!(!events
            .iter()
            .any(|event| event.master_event_id == Some(999)));
    }

    #[test]
    fn jp_master_extends_legend_races_after_bundled_horizon() {
        crate::store::requireStoreData!();
        let connection = Connection::open_in_memory().expect("in-memory database should open");
        connection
            .execute_batch(
                r#"
                CREATE TABLE legend_race (
                    id INTEGER, image_id INTEGER, race_instance_id INTEGER,
                    start_date INTEGER, end_date INTEGER
                );
                CREATE TABLE race_instance (id INTEGER, race_id INTEGER);
                CREATE TABLE race (id INTEGER, course_set INTEGER);
                CREATE TABLE race_course_set (id INTEGER, distance INTEGER, ground INTEGER);
                CREATE TABLE text_data (category INTEGER, "index" INTEGER, text TEXT);
                INSERT INTO race VALUES (12017, 10808), (12046, 10501);
                INSERT INTO race_course_set VALUES (10808, 2400, 1), (10501, 1200, 1);
                INSERT INTO race_instance VALUES (1204501, 12046), (1204502, 12046);
                INSERT INTO race_instance VALUES (1201701, 12017), (1201702, 12017);
                INSERT INTO text_data VALUES
                    (28, 1201701, '東京優駿（日本ダービー） HARD'),
                    (28, 1201702, '東京優駿（日本ダービー） HARD'),
                    (28, 1204501, 'スプリンターズステークス HARD'),
                    (28, 1204502, 'スプリンターズステークス HARD');
                "#,
            )
            .expect("legend race test schema should build");
        connection
            .execute(
                "INSERT INTO legend_race VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    136,
                    10_690_102,
                    1_204_501,
                    utc_date(2026, 8, 9, 3).timestamp(),
                    utc_date(2026, 8, 11, 19).timestamp()
                ],
            )
            .expect("first legend opponent should insert");
        connection
            .execute(
                "INSERT INTO legend_race VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    137,
                    112_001,
                    1_204_502,
                    utc_date(2026, 8, 11, 20).timestamp(),
                    utc_date(2026, 8, 14, 19).timestamp()
                ],
            )
            .expect("second legend opponent should insert");
        connection
            .execute(
                "INSERT INTO legend_race VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    80,
                    103_101,
                    1_201_701,
                    utc_date(2024, 5, 5, 3).timestamp(),
                    utc_date(2024, 5, 7, 19).timestamp()
                ],
            )
            .expect("bundled-boundary first opponent should insert");
        connection
            .execute(
                "INSERT INTO legend_race VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    81,
                    103_301,
                    1_201_702,
                    utc_date(2024, 5, 7, 20).timestamp(),
                    utc_date(2024, 5, 10, 19).timestamp()
                ],
            )
            .expect("bundled-boundary second opponent should insert");

        let bundled_count = load_timeline_legend_races(None)
            .expect("bundled legend data should parse")
            .len();
        let races = load_timeline_legend_races(Some(&connection))
            .expect("JP master legend data should merge");
        let added = races.last().expect("master should append one race cycle");

        assert_eq!(races.len(), bundled_count + 1);
        assert_eq!(added.index, bundled_count);
        assert_eq!(added.race_name, "Sprinters Stakes Legend Race");
        assert_eq!(added.course.as_deref(), Some("1200m - Short - Turf"));
        assert_eq!(
            added
                .bosses
                .iter()
                .filter_map(|boss| boss.card_id)
                .collect::<Vec<_>>(),
            [106_901, 112_001]
        );
        assert_eq!(
            added
                .bosses
                .iter()
                .map(|boss| boss.name.as_str())
                .collect::<Vec<_>>(),
            ["Sakura Chiyono O (Original)", "Calstone Light O (Original)"]
        );
    }

    #[test]
    fn bundled_legend_races_match_exact_live_news_days() {
        crate::store::requireStoreData!();
        let mut races =
            load_timeline_legend_races(None).expect("legend timeline data should parse");
        let news = crate::generators::jp_events::legend_race_timeline_metadata()
            .expect("legend news metadata should parse");
        merge_legend_race_news(&mut races, &news);

        assert!(races.iter().all(|race| race.image_path.is_some()));
        assert_eq!(
            races
                .iter()
                .filter(|race| race.source_post_id.is_some())
                .count(),
            17
        );
        assert!(races
            .iter()
            .filter_map(|race| race.image_path.as_deref())
            .all(
                |path| path.starts_with("assets/timeline-images/events/legend-race/")
                    && path.ends_with(".webp")
            ));
        assert!(races.iter().any(|race| {
            race.image_url.as_deref() == Some(super::LEGEND_RACE_FALLBACK_IMAGE_URL)
                && race.image_path.as_deref() == Some(super::LEGEND_RACE_FALLBACK_IMAGE_PATH)
        }));
    }

    #[test]
    fn campaign_news_enriches_master_assets_and_adds_only_unmatched_posts() {
        crate::store::requireStoreData!();
        let mut campaigns = load_timeline_campaigns(&mission_connection())
            .expect("campaign timeline data should load");
        let news = campaign_timeline_metadata().expect("campaign news should load");
        let matched = merge_campaign_news(&mut campaigns, &news);
        assert!(campaigns
            .iter()
            .any(|campaign| campaign.title.is_some() && campaign.image_url.is_some()));

        let mut events = timeline_events().expect("specialized news events should load");
        append_unmatched_campaign_news(&mut events, &news, &matched);
        assert!(events.iter().any(|event| {
            event.kind == NewsTimelineKind::Campaign
                && event.image_url.is_some()
                && (event.end_at - event.start_at).num_days() == 14
        }));
        assert_eq!(
            events
                .iter()
                .map(|event| event.source_post_id)
                .collect::<BTreeSet<_>>()
                .len(),
            events.len()
        );
    }

    #[test]
    fn official_en_news_dates_override_campaign_projection() {
        let mut confirmed = empty_confirmed_date_lookup();
        confirmed.global_news.insert(
            994,
            GlobalNewsTimelineMetadata {
                start_at: utc_date(2026, 8, 26, 22),
                end_at: Some(utc_date(2026, 12, 30, 14) + Duration::minutes(59)),
                title: "A special Umayuru Celebration has begun!".to_string(),
                description: Some("Official EN description".to_string()),
            },
        );
        let jp_start = utc_date(2022, 10, 17, 3);
        let event = NewsTimelineEvent {
            key: "campaign-994".to_string(),
            kind: NewsTimelineKind::Campaign,
            title: "Campaign to Commemorate the Release of \"Uma-Yuru\"".to_string(),
            start_at: jp_start,
            end_at: jp_start + Duration::days(14),
            image_url: None,
            description: None,
            source_post_id: 994,
        };
        let timeline_event = news_timeline_event(
            &event,
            &confirmed,
            &[],
            &FamilyAdjustmentModels {
                models: BTreeMap::new(),
            },
            FALLBACK_ACCELERATION_RATE,
        );

        assert_eq!(
            timeline_event.global_release_date,
            utc_date(2026, 8, 26, 22)
        );
        assert_eq!(
            timeline_event.estimated_end_date,
            utc_date(2026, 12, 30, 14) + Duration::minutes(59)
        );
        assert_eq!(
            timeline_event.title,
            "A special Umayuru Celebration has begun!"
        );
        assert_eq!(
            timeline_event.description.as_deref(),
            Some("Official EN description")
        );
        assert_eq!(timeline_event.prediction.kind, PredictionKind::Confirmed);
    }

    #[test]
    fn jp_only_external_collaborations_stay_out_until_en_news_exists() {
        crate::store::requireStoreData!();
        let campaigns = campaign_timeline_metadata().expect("campaign news should load");
        let number = campaigns
            .iter()
            .find(|campaign| campaign.source_post_id == 1013)
            .expect("Number collaboration should exist in JP news");
        let umayuru = campaigns
            .iter()
            .find(|campaign| campaign.source_post_id == 994)
            .expect("Umayuru campaign should exist in JP news");
        let mut confirmed = empty_confirmed_date_lookup();

        assert!(!include_jp_campaign(number, &confirmed));
        assert!(include_jp_campaign(umayuru, &confirmed));

        confirmed.global_news.insert(
            1013,
            GlobalNewsTimelineMetadata {
                start_at: utc_date(2026, 10, 20, 3),
                end_at: None,
                title: number.title.clone(),
                description: None,
            },
        );
        assert!(include_jp_campaign(number, &confirmed));
    }

    #[test]
    fn mission_campaigns_match_different_region_ids_by_content() {
        let connection = mission_connection();
        connection
            .execute_batch(
                r#"
                INSERT INTO mission_data VALUES
                    (1, 4, 17, 10, 11, 12, 13, 14, 15, 16, 17, 18,
                     '2025/08/07 22:00:00', '2025/08/21 14:59:59');
                INSERT INTO text_data VALUES (187, 17, 'Golshi Week Special Missions');
                "#,
            )
            .expect("mission fixture should insert");
        let signature = [10, 11, 12, 13, 14, 15, 16, 17, 18];
        let mut signatures = BTreeMap::new();
        signatures.insert(signature, 1);
        let mut campaigns = vec![TimelineCampaign {
            campaign_id: 17,
            global_mission_event_id: None,
            jp_mission_event_id: Some(46),
            jp_title: None,
            mission_fingerprint: Some(mission_signature_fingerprint(&signatures)),
            image: "17.webp".to_string(),
            start_at: utc_date(2021, 4, 30, 3),
            end_at: utc_date(2021, 5, 14, 19),
            title: None,
            description: None,
            image_url: None,
            image_path: None,
            confirmed_global_start: None,
            confirmed_global_end: None,
            source_post_id: None,
        }];

        merge_global_mission_campaigns(&connection, &mut campaigns)
            .expect("global mission campaign should merge");

        assert_eq!(
            campaigns[0].title.as_deref(),
            Some("Golshi Week Special Missions")
        );
        assert_eq!(
            campaigns[0].confirmed_global_start,
            Some(utc_date(2025, 8, 7, 22))
        );
        assert_eq!(campaigns[0].global_mission_event_id, Some(17));
        assert_eq!(
            campaigns[0].description.as_deref(),
            Some("1 limited-time mission")
        );
    }

    #[test]
    fn recurring_mission_contents_do_not_confirm_a_future_jp_edition() {
        crate::store::requireStoreData!();
        let connection = mission_connection();
        connection
            .execute_batch(
                "INSERT INTO mission_data VALUES
             (1,4,202,10,11,12,13,14,15,90,43,150,
              '2026/10/01 15:00:00','2026/10/08 14:59:59');",
            )
            .unwrap();
        let fingerprint = mission_signature_fingerprint(&BTreeMap::from([(
            [10, 11, 12, 13, 14, 15, 90, 43, 150],
            1,
        )]));
        let mut campaigns = load_timeline_campaigns(&mission_connection()).unwrap();
        assert!(!campaigns.iter().any(|campaign| campaign.campaign_id == 28));
        for campaign in campaigns
            .iter_mut()
            .filter(|campaign| [202, 474].contains(&campaign.campaign_id))
        {
            campaign.mission_fingerprint = Some(fingerprint.clone());
        }
        // Input order must not decide which year's mission gets confirmed.
        campaigns.reverse();
        merge_global_mission_campaigns(&connection, &mut campaigns).unwrap();
        assert_eq!(
            campaigns
                .iter()
                .filter(|campaign| campaign.global_mission_event_id == Some(202))
                .count(),
            1
        );
        assert_eq!(
            campaigns
                .iter()
                .find(|campaign| campaign.campaign_id == 202)
                .unwrap()
                .global_mission_event_id,
            Some(202)
        );
        assert!(campaigns
            .iter()
            .find(|campaign| campaign.campaign_id == 474)
            .unwrap()
            .confirmed_global_start
            .is_none());

        let anchors = [CalibrationAnchor {
            jp: utc_date(2022, 11, 28, 0),
            global: utc_date(2026, 9, 28, 22),
        }];
        let confirmed = empty_confirmed_date_lookup();
        let adjustments = super::build_family_adjustment_models(
            &[],
            &[],
            &[],
            &campaigns,
            &[],
            &confirmed,
            &anchors,
            1.471,
        );
        let news = campaign_timeline_metadata().unwrap();
        let matched = merge_campaign_news(&mut campaigns, &news);
        let mut events = Vec::new();
        append_unmatched_campaign_news(&mut events, &news, &matched);
        assert!(!events.iter().any(|event| event.source_post_id == 1172));
        for post_id in [1177, 1211] {
            let event = events
                .iter()
                .find(|event| event.source_post_id == post_id)
                .unwrap();
            let predicted = news_timeline_event(event, &confirmed, &anchors, &adjustments, 1.471);
            assert!(predicted.global_release_date > utc_date(2026, 11, 1, 0));
        }
        let anniversary = campaigns
            .iter()
            .find(|campaign| campaign.campaign_id == 374)
            .unwrap();
        let predicted =
            super::campaign_event(anniversary, &confirmed, &anchors, &adjustments, 1.471);
        assert!(predicted.global_release_date > utc_date(2027, 1, 1, 0));
    }

    #[test]
    fn jp_g1_mission_titles_are_standardized_without_a_global_mission_match() {
        assert_eq!(
            standardized_jp_mission_title("GⅠ記念ミッション フェブラリーS").as_deref(),
            Some("G1 Celebration Missions: February Stakes")
        );
        assert_eq!(
            standardized_jp_mission_title("春のGⅠ記念ミッション 第2弾 NHKマイルカップ").as_deref(),
            Some("Spring G1 Celebration Missions, Part 2: NHK Mile Cup")
        );
        assert_eq!(
            standardized_jp_mission_title("秋のGⅠ記念ミッション 第3弾 東京大賞典").as_deref(),
            Some("Fall G1 Celebration Missions, Part 3: Tokyo Daishoten")
        );
    }

    #[test]
    fn timeline_anniversaries_include_confirmed_and_projected_markers() {
        let mut lookup = empty_confirmed_date_lookup();
        lookup.anniversary.insert(1, utc_date(2025, 10, 26, 22));
        let anchors = anniversary_schedule_anchors(&lookup);
        let rate = calculate_recent_acceleration_rate(&anchors);
        let anniversaries =
            timeline_anniversaries_through(utc_date(2026, 7, 1, 22), &lookup, &anchors, rate, None);

        assert_eq!(anniversaries.len(), 2);
        assert_eq!(anniversaries[0].index, 1);
        assert_eq!(anniversaries[0].label, "0.5 Year Anniversary");
        assert_eq!(anniversaries[0].global_date, utc_date(2025, 10, 26, 22));
        assert_eq!(anniversaries[0].jp_date, utc_date(2021, 8, 24, 0));
        assert!(anniversaries[0].is_confirmed);
        assert_eq!(anniversaries[1].index, 2);
        assert_eq!(anniversaries[1].label, "1 Year Anniversary");
        assert_eq!(anniversaries[1].global_date, utc_date(2026, 3, 12, 22));
        assert_eq!(anniversaries[1].jp_date, utc_date(2022, 2, 24, 0));
        assert!(!anniversaries[1].is_confirmed);
    }

    #[test]
    fn closed_schedule_month_shifts_future_unconfirmed_anniversary_markers() {
        let mut lookup = empty_confirmed_date_lookup();
        lookup.anniversary.insert(1, utc_date(2025, 10, 26, 22));
        // A June banner closes June.
        lookup.character.insert(1, utc_date(2026, 6, 25, 22));
        let anchors = vec![CalibrationAnchor {
            jp: utc_date(2022, 2, 24, 0),
            global: utc_date(2026, 6, 26, 22),
        }];

        let anniversaries = timeline_anniversaries_through(
            utc_date(2026, 7, 1, 22),
            &lookup,
            &anchors,
            FALLBACK_ACCELERATION_RATE,
            Some(utc_date(2022, 1, 1, 0)),
        );

        assert_eq!(anniversaries.len(), 2);
        assert_eq!(anniversaries[0].global_date, utc_date(2025, 10, 26, 22));
        assert!(anniversaries[0].is_confirmed);
        assert_eq!(anniversaries[0].schedule_adjustment_days, None);
        assert_eq!(anniversaries[1].global_date, utc_date(2026, 7, 1, 22));
        assert!(!anniversaries[1].is_confirmed);
        assert_eq!(anniversaries[1].schedule_adjustment_days, Some(5));
    }

    #[test]
    fn closed_schedule_month_does_not_drag_past_anniversary_markers_forward() {
        let mut lookup = empty_confirmed_date_lookup();
        lookup.anniversary.insert(1, utc_date(2025, 10, 26, 22));
        // A June banner closes June.
        lookup.character.insert(1, utc_date(2026, 6, 25, 22));
        let anchors = anniversary_schedule_anchors(&lookup);
        let rate = calculate_recent_acceleration_rate(&anchors);

        let anniversaries = timeline_anniversaries_through(
            utc_date(2026, 7, 1, 22),
            &lookup,
            &anchors,
            rate,
            Some(utc_date(2022, 7, 20, 0)),
        );

        assert_eq!(anniversaries.len(), 2);
        assert_eq!(anniversaries[1].global_date, utc_date(2026, 3, 12, 22));
        assert_eq!(anniversaries[1].schedule_adjustment_days, None);
    }

    #[test]
    fn future_unconfirmed_dates_are_extrapolated_from_latest_anchor() {
        let anchors = vec![
            CalibrationAnchor {
                jp: utc_date(2022, 4, 1, 0),
                global: utc_date(2026, 5, 1, 22),
            },
            CalibrationAnchor {
                jp: utc_date(2022, 4, 11, 0),
                global: utc_date(2026, 5, 8, 22),
            },
            CalibrationAnchor {
                jp: utc_date(2022, 4, 21, 0),
                global: utc_date(2026, 5, 15, 22),
            },
        ];
        let rate = calculate_recent_acceleration_rate(&anchors);
        let prediction = calculate_global_date(utc_date(2022, 5, 1, 3), None, &anchors, rate);

        assert_eq!(prediction.kind, PredictionKind::Extrapolated);
        assert!(prediction.global_date > utc_date(2026, 5, 15, 22));
    }

    #[test]
    fn acceleration_rate_resists_single_month_anniversary_slowdown() {
        // 10 steady intervals at 1.4x (14 JP days / 10 global days) followed by one slow 1.0x gap.
        let mut anchors = Vec::new();
        let mut jp = utc_date(2022, 1, 1, 0);
        let mut global = utc_date(2026, 1, 1, 22);
        anchors.push(CalibrationAnchor { jp, global });

        for _ in 0..10 {
            jp += Duration::days(14);
            global += Duration::days(10);
            anchors.push(CalibrationAnchor { jp, global });
        }

        jp += Duration::days(14);
        global += Duration::days(14);
        anchors.push(CalibrationAnchor { jp, global });

        let rate = calculate_recent_acceleration_rate(&anchors);
        assert!(
            (rate - 1.4).abs() < 0.02,
            "expected steady pace near 1.4x despite one slow gap, got {rate}"
        );
    }

    #[test]
    fn acceleration_rate_drops_anchors_older_than_one_year_window() {
        // Older anchors at 1.8x should expire once a full 365-day window runs at 1.3x.
        let mut anchors = Vec::new();
        let mut jp = utc_date(2021, 3, 1, 0);
        let mut global = utc_date(2025, 7, 1, 22);
        anchors.push(CalibrationAnchor { jp, global });

        for _ in 0..12 {
            jp += Duration::days(18);
            global += Duration::days(10);
            anchors.push(CalibrationAnchor { jp, global });
        }

        for _ in 0..40 {
            jp += Duration::days(13);
            global += Duration::days(10);
            anchors.push(CalibrationAnchor { jp, global });
        }

        let rate = calculate_recent_acceleration_rate(&anchors);
        assert!(
            (rate - 1.3).abs() < 0.01,
            "expected rate to track the trailing 365-day 1.3x pace, got {rate}"
        );
    }

    #[test]
    fn acceleration_rate_normalizes_different_release_hours() {
        let anchors = vec![
            CalibrationAnchor {
                jp: utc_date(2021, 2, 24, 0),
                global: utc_date(2025, 6, 26, 0),
            },
            CalibrationAnchor {
                jp: utc_date(2021, 3, 10, 0),
                global: utc_date(2025, 7, 6, 22),
            },
            CalibrationAnchor {
                jp: utc_date(2021, 3, 24, 0),
                global: utc_date(2025, 7, 16, 22),
            },
        ];

        let rate = calculate_recent_acceleration_rate(&anchors);
        assert!(
            (rate - 1.4).abs() < 0.001,
            "expected exact 1.4x calendar-day slope regardless of UTC release hour, got {rate}"
        );
    }

    #[test]
    fn out_of_order_confirmed_banners_do_not_anchor_future_predictions() {
        let anchors = vec![
            CalibrationAnchor {
                jp: utc_date(2022, 7, 20, 0),
                global: utc_date(2026, 6, 25, 22),
            },
            CalibrationAnchor {
                jp: utc_date(2022, 10, 17, 0),
                global: utc_date(2025, 7, 13, 22),
            },
        ];
        let schedule_anchors = monotonic_schedule_anchors(&anchors);
        let rate = calculate_recent_acceleration_rate(&schedule_anchors);
        let prediction =
            calculate_global_date(utc_date(2022, 7, 29, 3), None, &schedule_anchors, rate);

        assert_eq!(schedule_anchors.len(), 1);
        assert_eq!(prediction.kind, PredictionKind::Extrapolated);
        assert!(prediction.global_date > utc_date(2026, 6, 25, 22));
    }

    #[test]
    fn closed_schedule_month_shifts_unknown_future_sequence() {
        let mut events = vec![
            test_timeline_event(
                "confirmed",
                utc_date(2022, 7, 20, 0),
                utc_date(2026, 6, 25, 22),
                true,
            ),
            test_timeline_event(
                "first-unconfirmed",
                utc_date(2022, 7, 29, 0),
                utc_date(2026, 6, 29, 22),
                false,
            ),
            test_timeline_event(
                "second-unconfirmed",
                utc_date(2022, 8, 8, 0),
                utc_date(2026, 7, 6, 22),
                false,
            ),
        ];
        let mut lookup = empty_confirmed_date_lookup();
        lookup.character.insert(1, utc_date(2026, 6, 25, 22));

        assert_eq!(latest_closed_global_month(&lookup), Some((2026, 6)));
        assert_eq!(
            first_release_after_global_month(2026, 6),
            utc_date(2026, 7, 1, 22)
        );

        let mut paid = test_timeline_event_with_type(
            "paid-unconfirmed",
            BannerTimelineEventType::PaidBanner,
            utc_date(2022, 7, 29, 0),
            utc_date(2026, 6, 29, 22),
            false,
        );
        paid.card_type = Some("character".to_string());
        events.push(paid);

        align_paid_banners_with_releases(&mut events, 2.25);
        apply_closed_schedule_adjustment(&mut events, &lookup);

        assert_eq!(events[1].global_release_date, utc_date(2026, 7, 1, 22));
        assert_eq!(events[2].global_release_date, utc_date(2026, 7, 8, 22));
        assert_eq!(events[3].global_release_date, utc_date(2026, 7, 1, 22));
        assert_eq!(events[1].prediction.schedule_adjustment_days, Some(2));
        assert_eq!(events[2].prediction.schedule_adjustment_days, Some(2));
    }

    #[test]
    fn missionCampaignAndOldStoryDoNotDelayFutureScouts() {
        let mut events = vec![
            test_timeline_event(
                "prior-character",
                utc_date(2022, 12, 12, 0),
                utc_date(2026, 10, 7, 22),
                true,
            ),
            test_timeline_event_with_type(
                "prior-story",
                BannerTimelineEventType::StoryEvent,
                utc_date(2022, 12, 12, 0),
                utc_date(2026, 10, 7, 22),
                true,
            ),
            test_timeline_event(
                "new-year-character",
                utc_date(2022, 12, 29, 0),
                utc_date(2026, 10, 20, 22),
                true,
            ),
            test_timeline_event(
                "latest-character",
                utc_date(2023, 1, 10, 0),
                utc_date(2026, 10, 24, 22),
                true,
            ),
            test_timeline_event_with_type(
                "latest-support",
                BannerTimelineEventType::SupportCardBanner,
                utc_date(2023, 1, 10, 0),
                utc_date(2026, 10, 27, 22),
                true,
            ),
            test_timeline_event_with_type(
                "mission-campaign",
                BannerTimelineEventType::Campaign,
                utc_date(2022, 12, 22, 0),
                utc_date(2026, 11, 10, 22),
                true,
            ),
            test_timeline_event_with_type(
                "old-story",
                BannerTimelineEventType::StoryEvent,
                utc_date(2022, 12, 29, 0),
                utc_date(2026, 10, 20, 22),
                false,
            ),
            test_timeline_event(
                "helios",
                utc_date(2023, 1, 20, 0),
                utc_date(2026, 11, 3, 22),
                false,
            ),
            test_timeline_event(
                "cb",
                utc_date(2023, 2, 24, 0),
                utc_date(2026, 11, 26, 22),
                false,
            ),
            test_timeline_event_with_type(
                "unconfirmed-campaign",
                BannerTimelineEventType::Campaign,
                utc_date(2023, 1, 14, 0),
                utc_date(2026, 10, 30, 22),
                false,
            ),
            test_timeline_event_with_type(
                "unconfirmed-paid",
                BannerTimelineEventType::PaidBanner,
                utc_date(2023, 1, 14, 0),
                utc_date(2026, 10, 30, 22),
                false,
            ),
        ];
        let mut lookup = empty_confirmed_date_lookup();
        // An October banner closes October.
        lookup.support.insert(1, utc_date(2026, 10, 27, 22));
        let before = events.clone();

        apply_closed_schedule_adjustment(&mut events, &lookup);
        apply_grouped_event_adjustment(&mut events);
        apply_closed_schedule_adjustment(&mut events, &lookup);

        for (event, original) in events.iter().zip(&before) {
            assert_eq!(
                event.global_release_date, original.global_release_date,
                "{}",
                event.id
            );
            assert_eq!(
                event.estimated_end_date, original.estimated_end_date,
                "{}",
                event.id
            );
        }
        assert_eq!(events[7].prediction.schedule_adjustment_days, None);
        assert_eq!(events[8].prediction.schedule_adjustment_days, None);
    }

    #[test]
    fn offsetCharacterAndSupportBannersKeepTheirConfirmedDates() {
        let mut lookup = empty_confirmed_date_lookup();
        lookup.character.insert(90002, utc_date(2026, 10, 24, 22));
        lookup.support.insert(90003, utc_date(2026, 10, 27, 22));
        let character = test_timeline_character_banner(90002, vec![100101]);
        let support = test_timeline_support_banner(90003, vec![30001]);
        let anchors = monotonic_schedule_anchors(&build_banner_confirmed_anchors(
            std::slice::from_ref(&character),
            std::slice::from_ref(&support),
            &lookup,
        ));
        assert_eq!(anchors.len(), 2);
        let rate = calculate_recent_acceleration_rate(&anchors);
        let future =
            calculate_global_date(support.start_at + Duration::days(10), None, &anchors, rate);
        assert_eq!(future.anchor_global_date, Some(utc_date(2026, 10, 27, 22)));
        let mut events = vec![
            super::character_event(&character, &BTreeMap::new(), &lookup, &anchors, rate),
            super::support_event(
                &support,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &lookup,
                &anchors,
                rate,
            ),
        ];
        apply_closed_schedule_adjustment(&mut events, &lookup);
        apply_grouped_event_adjustment(&mut events);

        assert_eq!(events[0].global_release_date, utc_date(2026, 10, 24, 22));
        assert_eq!(events[1].global_release_date, utc_date(2026, 10, 27, 22));
        assert!(events.iter().all(|event| event.is_confirmed));
    }

    #[test]
    fn bundled_support_card_names_resolve_future_jp_cards() {
        crate::store::requireStoreData!();
        let names =
            load_bundled_support_card_names().expect("bundled support card name data should parse");

        assert_eq!(names.get(&30187).map(String::as_str), Some("Orfevre"));
        assert_eq!(names.get(&30214).map(String::as_str), Some("Fine Motion"));
    }

    #[test]
    fn support_event_includes_card_names_separately() {
        let banner = test_timeline_support_banner(30067, vec![30067]);
        let support_names = BTreeMap::from([(30067, "Symboli Rudolf".to_string())]);
        let support_card_names = BTreeMap::from([(30067, "Heirs to the Throne".to_string())]);
        let lookup = empty_confirmed_date_lookup();

        let event = super::support_event(
            &banner,
            &support_names,
            &support_card_names,
            &lookup,
            &[],
            FALLBACK_ACCELERATION_RATE,
        );

        assert_eq!(event.related_support_cards, ["Symboli Rudolf"]);
        assert_eq!(event.related_support_card_names, ["Heirs to the Throne"]);
    }

    #[test]
    fn rerun_banners_require_an_earlier_release_for_every_pickup() {
        let first_date = utc_date(2022, 1, 1, 3);
        let later_date = utc_date(2022, 2, 1, 3);
        let mut original = test_timeline_event_with_type(
            "original",
            BannerTimelineEventType::CharacterBanner,
            first_date,
            first_date,
            false,
        );
        original.gacha_type = Some(3);
        original.gacha_type_name = Some(gacha_type_name(3));
        original.card_type = Some("character".to_string());
        original.pickup_card_ids = vec![100_101];

        let mut same_day_duplicate = original.clone();
        same_day_duplicate.id = "same-day".to_string();

        let mut rerun = original.clone();
        rerun.id = "rerun".to_string();
        rerun.jp_release_date = later_date;

        let mut mixed_new_banner = rerun.clone();
        mixed_new_banner.id = "mixed-new".to_string();
        mixed_new_banner.jp_release_date = utc_date(2022, 3, 1, 3);
        mixed_new_banner.pickup_card_ids = vec![100_101, 100_202];

        let mut pick_two = test_timeline_event_with_type(
            "pick-two",
            BannerTimelineEventType::SupportCardBanner,
            later_date,
            later_date,
            false,
        );
        pick_two.gacha_type = Some(12);
        pick_two.gacha_type_name = Some(gacha_type_name(12));
        pick_two.card_type = Some("support".to_string());
        pick_two.pickup_card_ids = vec![30_001, 30_002];

        let mut events = vec![
            original,
            same_day_duplicate,
            rerun,
            mixed_new_banner,
            pick_two,
        ];
        annotate_rerun_banners(&mut events);

        assert!(!events[0].tags.contains(&"rerun-banner"));
        assert!(!events[1].tags.contains(&"rerun-banner"));
        assert!(events[2].tags.contains(&"rerun-banner"));
        assert!(!events[3].tags.contains(&"rerun-banner"));
        assert!(events[4].tags.contains(&"rerun-banner"));
        assert_eq!(gacha_type_name(12), "pick_2");
        assert_eq!(gacha_type_name(13), "special_guaranteed");
    }

    #[test]
    fn calendar_likelihood_marks_predicted_month_count_and_date_shape() {
        let mut events = vec![
            test_timeline_event_with_type(
                "confirmed-a",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 6, 1, 0),
                utc_date(2026, 5, 1, 22),
                true,
            ),
            test_timeline_event_with_type(
                "confirmed-b",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 6, 11, 0),
                utc_date(2026, 5, 8, 22),
                true,
            ),
            test_timeline_event_with_type(
                "confirmed-c",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 6, 21, 0),
                utc_date(2026, 5, 15, 22),
                true,
            ),
            test_timeline_event_with_type(
                "confirmed-d",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 7, 1, 0),
                utc_date(2026, 5, 22, 22),
                true,
            ),
            test_timeline_event_with_type(
                "predicted-a",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 7, 11, 0),
                utc_date(2026, 7, 2, 22),
                false,
            ),
            test_timeline_event_with_type(
                "predicted-b",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 7, 21, 0),
                utc_date(2026, 7, 9, 22),
                false,
            ),
            test_timeline_event_with_type(
                "predicted-c",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 8, 1, 0),
                utc_date(2026, 7, 16, 22),
                false,
            ),
            test_timeline_event_with_type(
                "predicted-d",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 8, 11, 0),
                utc_date(2026, 7, 23, 22),
                false,
            ),
            test_timeline_event_with_type(
                "predicted-e",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 8, 21, 0),
                utc_date(2026, 7, 30, 22),
                false,
            ),
        ];
        let model = CalendarLikelihoodModel::from_events(&events);

        annotate_calendar_likelihoods(&mut events, &model);

        let likelihood = events[4]
            .prediction
            .calendar_likelihood
            .as_ref()
            .expect("unconfirmed event should have calendar likelihood");
        assert_eq!(likelihood.month_character_banner_count, 5);
        assert_eq!(likelihood.weekday, "thursday");
        assert_eq!(likelihood.next_character_gap_days, Some(7));
        assert_eq!(likelihood.next_character_gap_probability, Some(1.0));
        assert!(likelihood.score > 0.0);
    }

    #[test]
    fn calendar_likelihood_uses_matching_event_type_date_shape() {
        let mut events = vec![
            test_timeline_event_with_type(
                "confirmed-character-a",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 6, 1, 0),
                utc_date(2026, 5, 4, 22),
                true,
            ),
            test_timeline_event_with_type(
                "confirmed-character-b",
                BannerTimelineEventType::CharacterBanner,
                utc_date(2022, 6, 11, 0),
                utc_date(2026, 5, 11, 22),
                true,
            ),
            test_timeline_event_with_type(
                "confirmed-story",
                BannerTimelineEventType::StoryEvent,
                utc_date(2022, 6, 2, 0),
                utc_date(2026, 5, 7, 22),
                true,
            ),
            test_timeline_event_with_type(
                "predicted-story",
                BannerTimelineEventType::StoryEvent,
                utc_date(2022, 6, 12, 0),
                utc_date(2026, 5, 14, 22),
                false,
            ),
        ];
        let model = CalendarLikelihoodModel::from_events(&events);

        annotate_calendar_likelihoods(&mut events, &model);

        let likelihood = events[3]
            .prediction
            .calendar_likelihood
            .as_ref()
            .expect("unconfirmed story event should have calendar likelihood");
        assert_eq!(likelihood.weekday, "thursday");
        assert_eq!(likelihood.weekday_probability, 1.0);
        assert!(model.event_type_likelihoods.iter().any(|likelihood| {
            likelihood.event_type == BannerTimelineEventType::StoryEvent
                && likelihood.samples == 1
                && likelihood
                    .weekday_likelihoods
                    .iter()
                    .any(|weekday| weekday.value == "thursday" && weekday.probability == 1.0)
        }));
        assert!(model.event_type_likelihoods.iter().any(|likelihood| {
            likelihood.event_type == BannerTimelineEventType::Campaign && likelihood.samples == 0
        }));
    }

    #[test]
    fn family_adjustments_do_not_leak_between_event_types() {
        let mut models = BTreeMap::new();
        models.insert(
            BannerTimelineEventType::ChampionsMeeting,
            FamilyAdjustmentModel {
                samples: vec![FamilyAdjustmentSample {
                    jp: utc_date(2022, 1, 1, 0),
                    adjustment_days: 3,
                }],
            },
        );
        let models = FamilyAdjustmentModels { models };
        let prediction = DatePrediction {
            global_date: utc_date(2026, 1, 1, 22),
            kind: PredictionKind::Extrapolated,
            acceleration_rate: Some(1.5),
            schedule_adjustment_days: None,
            anchor_jp_date: None,
            anchor_global_date: None,
        };

        let champions_prediction = apply_family_adjustment(
            prediction.clone(),
            BannerTimelineEventType::ChampionsMeeting,
            utc_date(2022, 1, 1, 0),
            &models,
        );
        let story_prediction = apply_family_adjustment(
            prediction,
            BannerTimelineEventType::StoryEvent,
            utc_date(2022, 1, 1, 0),
            &models,
        );

        assert_eq!(champions_prediction.global_date, utc_date(2026, 1, 4, 22));
        assert_eq!(champions_prediction.schedule_adjustment_days, Some(3));
        assert_eq!(story_prediction.global_date, utc_date(2026, 1, 1, 22));
        assert_eq!(story_prediction.schedule_adjustment_days, None);
    }

    #[test]
    fn paid_banner_aligns_with_same_day_confirmed_primary_banner() {
        let jp_date = utc_date(2023, 2, 24, 3);
        let primary_date = utc_date(2026, 12, 3, 22);
        let mut support = test_timeline_event_with_type(
            "support-banner-2023_30151",
            BannerTimelineEventType::SupportCardBanner,
            jp_date,
            primary_date,
            true,
        );
        support.estimated_end_date = utc_date(2026, 12, 17, 22);
        let mut paid = test_timeline_event_with_type(
            "paid-banner-50016",
            BannerTimelineEventType::PaidBanner,
            jp_date,
            utc_date(2026, 11, 21, 22),
            false,
        );
        paid.estimated_end_date = utc_date(2027, 1, 1, 22);
        paid.prediction.schedule_adjustment_days = Some(-12);
        let mut events = vec![paid, support];

        align_paid_banners_with_releases(&mut events, 1.5);

        assert_eq!(events[0].global_release_date, primary_date);
        assert_eq!(events[0].estimated_end_date, utc_date(2027, 1, 13, 22));
        assert_eq!(events[0].prediction.schedule_adjustment_days, Some(0));
    }

    #[test]
    fn confirmed_paid_banner_keeps_its_date() {
        let jp_date = utc_date(2023, 2, 24, 3);
        let primary_date = utc_date(2026, 12, 3, 22);
        let support = test_timeline_event_with_type(
            "support-banner-2023_30151",
            BannerTimelineEventType::SupportCardBanner,
            jp_date,
            primary_date,
            false,
        );
        let paid_date = utc_date(2026, 11, 21, 22);
        let paid = test_timeline_event_with_type(
            "paid-banner-50016",
            BannerTimelineEventType::PaidBanner,
            jp_date,
            paid_date,
            true,
        );
        let mut events = vec![paid, support];

        align_paid_banners_with_releases(&mut events, 1.5);

        assert_eq!(events[0].global_release_date, paid_date);
    }

    #[test]
    fn split_paid_pools_wait_for_pickup_debuts_but_not_reruns() {
        let release = utc_date(2026, 10, 19, 22);
        let mut debut = test_timeline_event_with_type(
            "debut",
            BannerTimelineEventType::CharacterBanner,
            utc_date(2022, 12, 29, 3),
            release,
            false,
        );
        debut.pickup_card_ids = vec![100101];
        let mut rerun = debut.clone();
        rerun.jp_release_date += Duration::days(90);
        rerun.global_release_date = release + Duration::days(90);
        let mut paid = test_timeline_event_with_type(
            "paid",
            BannerTimelineEventType::PaidBanner,
            utc_date(2022, 12, 25, 3),
            utc_date(2026, 9, 24, 22),
            false,
        );
        paid.card_type = Some("character".to_string());
        paid.pickup_card_ids = vec![100101];
        let mut sibling = paid.clone();
        sibling.pickup_card_ids.clear();
        let duration = paid.estimated_end_date - paid.global_release_date;
        let mut events = vec![paid, sibling, debut, rerun];
        align_paid_banners_with_releases(&mut events, 1.5);
        for event in &events[..2] {
            assert_eq!(event.global_release_date, release);
            assert_eq!(
                event.estimated_end_date - event.global_release_date,
                duration
            );
        }
    }

    #[test]
    fn paid_banners_use_only_confirmed_normal_releases_in_both_directions() {
        let character = test_timeline_event_with_type(
            "character",
            BannerTimelineEventType::CharacterBanner,
            utc_date(2023, 1, 1, 3),
            utc_date(2026, 10, 1, 22),
            true,
        );
        let support = test_timeline_event_with_type(
            "support",
            BannerTimelineEventType::SupportCardBanner,
            utc_date(2023, 1, 11, 3),
            utc_date(2026, 10, 7, 22),
            true,
        );
        let mut projected_support = support.clone();
        projected_support.is_confirmed = false;
        projected_support.global_release_date += Duration::days(120);
        let mut confirmed_paid = support.clone();
        confirmed_paid.event_type = BannerTimelineEventType::PaidBanner;
        confirmed_paid.global_release_date += Duration::days(240);
        // Same-day releases, the midpoint, and dates outside the known schedule.
        for (jp, expected) in [
            (utc_date(2023, 1, 1, 3), utc_date(2026, 10, 1, 22)),
            (utc_date(2023, 1, 6, 3), utc_date(2026, 10, 4, 22)),
            (utc_date(2023, 1, 11, 3), utc_date(2026, 10, 7, 22)),
            (utc_date(2022, 12, 29, 3), utc_date(2026, 9, 29, 22)),
            (utc_date(2023, 1, 14, 3), utc_date(2026, 10, 9, 22)),
        ] {
            for offset in [-12, 12] {
                let mut paid = test_timeline_event_with_type(
                    "paid",
                    BannerTimelineEventType::PaidBanner,
                    jp,
                    expected + Duration::days(offset),
                    false,
                );
                paid.prediction.schedule_adjustment_days = Some(offset);
                let duration = paid.estimated_end_date - paid.global_release_date;
                let mut events = vec![
                    paid,
                    support.clone(),
                    character.clone(),
                    projected_support.clone(),
                    confirmed_paid.clone(),
                ];
                align_paid_banners_with_releases(&mut events, 1.5);
                assert_eq!(events[0].global_release_date, expected);
                assert_eq!(events[0].estimated_end_date - expected, duration);
                assert_eq!(events[0].prediction.schedule_adjustment_days, Some(0));
                assert_eq!(events[1].global_release_date, support.global_release_date);
                assert_eq!(events[2].global_release_date, character.global_release_date);
                assert_eq!(
                    events[3].global_release_date,
                    projected_support.global_release_date
                );
                assert_eq!(
                    events[4].global_release_date,
                    confirmed_paid.global_release_date
                );
            }
        }
    }

    fn test_timeline_event(
        id: &str,
        jp_release_date: chrono::DateTime<chrono::Utc>,
        global_release_date: chrono::DateTime<chrono::Utc>,
        is_confirmed: bool,
    ) -> BannerTimelineEvent {
        test_timeline_event_with_type(
            id,
            BannerTimelineEventType::CharacterBanner,
            jp_release_date,
            global_release_date,
            is_confirmed,
        )
    }

    #[test]
    fn step_up_timeline_keeps_character_and_support_rounds_separate() {
        crate::store::requireStoreData!();
        let banners = load_timeline_paid_banners()
            .unwrap()
            .into_iter()
            .filter(|banner| (50073..=50082).contains(&banner.gacha_id))
            .collect::<Vec<_>>();
        let events = super::paid_events(
            &banners,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &empty_confirmed_date_lookup(),
            &[],
            FALLBACK_ACCELERATION_RATE,
        )
        .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].gacha_id, Some(50073));
        assert_eq!(events[1].gacha_id, Some(50078));
        assert_eq!(events[1].title, "SSR Support Select Step-Up");
        assert_eq!(events[1].gacha_ids, vec![50078, 50079, 50080, 50081, 50082]);
        assert!(events[1].banner_duration_days > 30);
    }

    #[test]
    #[allow(non_snake_case)]
    fn laterPaidBannersRetainCardPoolTitles() {
        crate::store::requireStoreData!();
        let names = super::common::read_character_names().unwrap();
        let character_names = names
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(id, entry)| Some((id.parse().ok()?, entry["name"].as_str()?.to_string())))
            .collect::<BTreeMap<_, _>>();
        let support_names = load_umapyoi_support_character_names(&character_names).unwrap();
        let banners =
            crate::generators::jp_events::additional_gacha_banner_events(&BTreeSet::new(), &[])
                .unwrap();
        for (id, expected, count) in [
            (50224, "Maruzensky + 85 more", 86),
            (50225, "Hokko Tarumae + 71 more", 72),
            (50226, "Neo Universe + 12 more", 13),
            (50228, "Orfevre + 14 more", 15),
            (50235, "★3 Guaranteed Summer Vacation", 0),
        ] {
            let banner = banners.iter().find(|banner| banner.gacha_id == id).unwrap();
            let event = super::additional_gacha_event(
                banner,
                &character_names,
                &support_names,
                &BTreeMap::new(),
                &empty_confirmed_date_lookup(),
                &[],
                FALLBACK_ACCELERATION_RATE,
            )
            .unwrap();
            assert_eq!(event.title, expected);
            assert_eq!(event.pickup_card_ids.len(), count);
            assert_eq!(event.gacha_type, Some(5));
            if event.card_type.as_deref() == Some("character") {
                assert!(event.related_support_cards.is_empty());
            } else {
                assert!(event.related_characters.is_empty());
            }
        }
    }

    fn empty_confirmed_date_lookup() -> ConfirmedDateLookup {
        ConfirmedDateLookup {
            character: BTreeMap::new(),
            support: BTreeMap::new(),
            paid: BTreeMap::new(),
            story: BTreeMap::new(),
            champions: BTreeMap::new(),
            legend: BTreeMap::new(),
            campaign: BTreeMap::new(),
            csv_campaigns: BTreeMap::new(),
            news_events: BTreeMap::new(),
            global_news: BTreeMap::new(),
            anniversary: BTreeMap::new(),
            skipped_characters: BTreeSet::new(),
            skipped_supports: BTreeSet::new(),
            absorbed_characters: BTreeSet::new(),
            absorbed_supports: BTreeSet::new(),
            merged_character_gachas: BTreeMap::new(),
            merged_support_gachas: BTreeMap::new(),
            character_end_dates: BTreeMap::new(),
            support_end_dates: BTreeMap::new(),
            paid_end_dates: BTreeMap::new(),
            preliminary_characters: BTreeSet::new(),
            preliminary_supports: BTreeSet::new(),
            preliminary_paid: BTreeSet::new(),
            preliminary_story: BTreeSet::new(),
            preliminary_champions: BTreeSet::new(),
            preliminary_legend: BTreeSet::new(),
            preliminary_campaign: BTreeSet::new(),
            preliminary_anniversary: BTreeSet::new(),
            end_dates: BTreeMap::new(),
            csv_end_dates: BTreeMap::new(),
            hidden: BTreeSet::new(),
        }
    }

    #[test]
    fn champions_news_and_artwork_belong_to_the_same_edition() {
        crate::store::requireStoreData!();
        let mut past = test_timeline_event_with_type(
            "champions-meeting-11",
            BannerTimelineEventType::ChampionsMeeting,
            utc_date(2022, 4, 22, 3),
            utc_date(2026, 4, 20, 22),
            true,
        );
        past.title = "Aries Cup".to_string();
        let mut future = test_timeline_event_with_type(
            "champions-meeting-23",
            BannerTimelineEventType::ChampionsMeeting,
            utc_date(2023, 4, 13, 3),
            utc_date(2027, 1, 3, 22),
            false,
        );
        future.title = "Aries Cup".to_string();
        future.image =
            "https://prd-info-umamusume.akamaized.net/announce/1271/Thumbnail/banner_30310402.png"
                .to_string();
        let mut events = vec![past, future];
        super::attach_umapyoi_urls(&mut events, &empty_confirmed_date_lookup()).unwrap();
        assert_eq!(
            events[0].umapyoi_url.as_deref(),
            Some("https://umapyoi.net/en/news/747")
        );
        assert!(events[0].image.contains("banner_30310401_"));
        assert_eq!(
            events[0].image_path.as_deref(),
            Some("assets/timeline-images/events/champions-meeting/global-747.webp")
        );
        assert_eq!(
            events[1].umapyoi_url.as_deref(),
            Some("https://umapyoi.net/news/1271?lang=jp")
        );
        assert!(events[1].image.contains("banner_30310402.png"));
    }

    fn test_character_banner(
        gacha_id: i64,
        start_at: chrono::DateTime<chrono::Utc>,
        pickup_card_ids: Vec<i64>,
    ) -> CharacterBanner {
        CharacterBanner {
            gacha_id,
            gacha_type: None,
            year: 2025,
            image: format!("2025_{gacha_id}.webp"),
            start_date: String::new(),
            end_date: String::new(),
            pickup_card_ids,
            image_path: String::new(),
            start_date_string: String::new(),
            end_date_string: String::new(),
            start_at,
            end_at: start_at + chrono::Duration::days(10),
        }
    }

    fn test_support_banner(
        gacha_id: i64,
        start_at: chrono::DateTime<chrono::Utc>,
        pickup_card_ids: Vec<i64>,
    ) -> SupportBanner {
        SupportBanner {
            gacha_id,
            gacha_type: None,
            year: 2025,
            image: format!("2025_{gacha_id}.webp"),
            start_date: String::new(),
            end_date: String::new(),
            pickup_card_ids,
            start_at,
            end_at: start_at + chrono::Duration::days(10),
        }
    }

    #[test]
    #[allow(non_snake_case)]
    fn fillMasterPickupsPrefersPickupsThenRecommendationsAndKeepsListedCards() {
        let date = utc_date(2026, 11, 2, 3);
        let gacha = |gacha_id,
                     gacha_type,
                     pickup_card_ids: Vec<i64>,
                     recommended_card_ids: Vec<i64>,
                     select_card_ids: Vec<i64>| crate::jp_names::JpGacha {
            gacha_id,
            gacha_type,
            card_type: 1,
            start_date: date,
            end_date: date,
            pickup_card_ids,
            recommended_card_ids,
            select_card_ids,
        };
        let master = [
            gacha(30480, 11, vec![], vec![101602, 113501], vec![]),
            gacha(30478, 3, vec![110101], vec![110101, 100101], vec![]),
            gacha(30476, 3, vec![], vec![], vec![]),
            gacha(30479, 3, vec![30300], vec![], vec![]),
            gacha(30485, 12, vec![], vec![], vec![30275, 30282]),
            gacha(30477, 12, vec![], vec![], vec![30275, 30282]),
            gacha(50254, 15, vec![], vec![], vec![30264, 30289]),
            gacha(50240, 14, vec![], vec![], vec![30001, 30002]),
        ];
        let mut characters = vec![
            test_timeline_character_banner(30480, vec![]),
            test_timeline_character_banner(30478, vec![]),
            test_timeline_character_banner(30476, vec![]),
            test_timeline_character_banner(30474, vec![]),
        ];
        let mut supports = vec![
            test_timeline_support_banner(30479, vec![30299]),
            test_timeline_support_banner(30485, vec![]),
            test_timeline_support_banner(30477, vec![30299]),
        ];
        let paid_banner = |gacha_id, gacha_type| TimelinePaidBanner {
            gacha_id,
            gacha_type,
            card_type: "support".to_string(),
            year: 2026,
            image: String::new(),
            image_path: String::new(),
            start_at: date,
            end_at: date,
            pickup_card_ids: Vec::new(),
        };
        let mut paid = vec![paid_banner(50254, 15), paid_banner(50240, 14)];

        fillMasterPickups(&master, &mut characters, &mut supports, &mut paid, &mut []);

        let pickups: Vec<Vec<i64>> = characters
            .into_iter()
            .map(|banner| banner.pickup_card_ids)
            .collect();
        assert_eq!(
            pickups,
            [vec![101602, 113501], vec![110101], vec![], vec![]]
        );
        let pickups: Vec<Vec<i64>> = supports
            .into_iter()
            .map(|banner| banner.pickup_card_ids)
            .collect();
        assert_eq!(pickups, [vec![30299], vec![30275, 30282], vec![30299]]);
        assert_eq!(paid[0].pickup_card_ids, [30264, 30289]);
        assert!(paid[1].pickup_card_ids.is_empty());
    }

    fn test_timeline_character_banner(
        gacha_id: i64,
        pickup_card_ids: Vec<i64>,
    ) -> TimelineCharacterBanner {
        TimelineCharacterBanner {
            gacha_id,
            year: 2022,
            image: format!("2022_{gacha_id}.webp"),
            image_path: format!("assets/images/character/banner/2022_{gacha_id}.webp"),
            start_at: utc_date(2022, 10, 17, 3),
            end_at: utc_date(2022, 10, 24, 2),
            pickup_card_ids,
        }
    }

    fn test_timeline_support_banner(
        gacha_id: i64,
        pickup_card_ids: Vec<i64>,
    ) -> TimelineSupportBanner {
        TimelineSupportBanner {
            gacha_id,
            year: 2022,
            image: format!("2022_{gacha_id}.webp"),
            image_path: format!("assets/images/support/banner/2022_{gacha_id}.webp"),
            start_at: utc_date(2022, 10, 17, 3),
            end_at: utc_date(2022, 10, 24, 2),
            pickup_card_ids,
        }
    }

    fn anniversary_schedule_anchors(lookup: &ConfirmedDateLookup) -> Vec<CalibrationAnchor> {
        let banner_anchors = vec![
            CalibrationAnchor {
                jp: utc_date(2022, 2, 16, 0),
                global: utc_date(2026, 3, 5, 22),
            },
            CalibrationAnchor {
                jp: utc_date(2022, 2, 24, 0),
                global: utc_date(2026, 3, 12, 22),
            },
            CalibrationAnchor {
                jp: utc_date(2022, 3, 7, 0),
                global: utc_date(2026, 3, 22, 22),
            },
        ];

        build_anniversary_schedule_anchors(&banner_anchors, lookup)
    }

    fn test_timeline_event_with_type(
        id: &str,
        event_type: BannerTimelineEventType,
        jp_release_date: chrono::DateTime<chrono::Utc>,
        global_release_date: chrono::DateTime<chrono::Utc>,
        is_confirmed: bool,
    ) -> BannerTimelineEvent {
        BannerTimelineEvent {
            id: id.to_string(),
            event_type,
            source: "test",
            global_mission_event_id: None,
            gacha_id: None,
            gacha_ids: Vec::new(),
            gacha_type: None,
            gacha_type_name: None,
            card_type: None,
            year: None,
            image: String::new(),
            image_path: None,
            title: id.to_string(),
            description: None,
            jp_release_date,
            global_release_date,
            estimated_end_date: global_release_date,
            is_confirmed,
            is_preliminary: false,
            banner_duration_days: 7,
            tags: Vec::new(),
            pickup_card_ids: Vec::new(),
            related_characters: Vec::new(),
            related_support_cards: Vec::new(),
            related_support_card_names: Vec::new(),
            gametora_url: None,
            umapyoi_url: None,
            prediction: PredictionInfo {
                kind: if is_confirmed {
                    PredictionKind::Confirmed
                } else {
                    PredictionKind::Extrapolated
                },
                acceleration_rate: None,
                schedule_adjustment_days: None,
                calendar_likelihood: None,
                anchor_jp_date: None,
                anchor_global_date: None,
            },
            preliminary_changes: None,
        }
    }

    #[test]
    #[allow(non_snake_case)]
    fn mergedGlobalSupportBannerMatchesUpdatesPickupsAndAbsorbsNeighbor() {
        let mut jp_30151 = test_timeline_support_banner(
            30151,
            vec![30134, 20056, 20057, 20058, 20059, 10088, 10089, 10091],
        );
        jp_30151.start_at = utc_date(2023, 2, 24, 3);
        jp_30151.end_at = utc_date(2023, 3, 20, 2);
        let mut jp_30155 = test_timeline_support_banner(30155, vec![30137, 20060]);
        jp_30155.start_at = utc_date(2023, 3, 20, 3);
        jp_30155.end_at = utc_date(2023, 3, 29, 3);
        let mut jp_distant_rerun = test_timeline_support_banner(30999, vec![30137]);
        jp_distant_rerun.start_at = utc_date(2024, 1, 1, 3);
        jp_distant_rerun.end_at = utc_date(2024, 1, 10, 3);

        let mut global_30151 = test_support_banner(
            30151,
            utc_date(2026, 12, 1, 22),
            vec![
                30134, 30137, 20056, 20057, 20058, 20059, 20060, 10088, 10089, 10091,
            ],
        );
        global_30151.end_at = utc_date(2026, 12, 25, 22) - chrono::Duration::seconds(1);

        let mut supports = vec![jp_30151, jp_30155, jp_distant_rerun];
        let mut lookup = empty_confirmed_date_lookup();
        assert!(super::support_banner_matches_timeline(
            &global_30151,
            &supports[0]
        ));
        lookup.support.insert(30151, global_30151.start_at);
        lookup.preliminary_supports.insert(30151);

        super::applyGlobalBannerOverrides(
            &[],
            &[global_30151.clone()],
            &mut [],
            &mut supports,
            &mut lookup,
            true,
        );

        assert!(supports[0].pickup_card_ids.contains(&30137));
        assert!(supports[0].pickup_card_ids.contains(&20060));
        assert!(lookup.absorbed_supports.contains(&30155));
        assert!(!lookup.absorbed_supports.contains(&30999));
        assert_eq!(lookup.merged_support_gachas.get(&30151), Some(&vec![30155]));
        assert_eq!(
            lookup.support_end_dates.get(&30151).copied(),
            Some(utc_date(2026, 12, 25, 22))
        );
        // Preliminary banner must not close November 2026 on its own.
        assert_eq!(latest_closed_global_month(&lookup), None);
    }

    #[test]
    #[allow(non_snake_case)]
    fn preliminaryBannerEventsKeepIsConfirmedFalseAndSkipAdjustments() {
        let mut jp_30151 = test_timeline_support_banner(30151, vec![30134, 30137]);
        jp_30151.start_at = utc_date(2023, 2, 24, 3);
        jp_30151.end_at = utc_date(2023, 3, 20, 2);

        let mut lookup = empty_confirmed_date_lookup();
        lookup.support.insert(30151, utc_date(2026, 12, 1, 22));
        lookup.preliminary_supports.insert(30151);
        lookup
            .support_end_dates
            .insert(30151, utc_date(2026, 12, 25, 22));

        let support_names = BTreeMap::from([
            (30134, "Mejiro Ramonu".to_string()),
            (30137, "Progenitors and Guides".to_string()),
        ]);
        let event = super::support_event(
            &jp_30151,
            &support_names,
            &BTreeMap::new(),
            &lookup,
            &[],
            FALLBACK_ACCELERATION_RATE,
        );

        assert!(!event.is_confirmed);
        assert!(event.is_preliminary);
        assert_eq!(event.prediction.kind, PredictionKind::Preliminary);
        assert_eq!(event.global_release_date, utc_date(2026, 12, 1, 22));
        assert_eq!(event.estimated_end_date, utc_date(2026, 12, 25, 22));
        assert_eq!(event.banner_duration_days, 24);
    }

    #[test]
    #[allow(non_snake_case)]
    fn groupSupportCardsUseGroupNameInsteadOfSourceUma() {
        crate::store::requireStoreData!();
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                r#"
                CREATE TABLE support_card_data (
                    id INTEGER PRIMARY KEY,
                    chara_id INTEGER NOT NULL,
                    support_card_type INTEGER NOT NULL
                );
                CREATE TABLE text_data (
                    category INTEGER NOT NULL,
                    "index" INTEGER NOT NULL,
                    text TEXT NOT NULL
                );
                INSERT INTO support_card_data VALUES
                    (30134, 1086, 1),
                    (30137, 9040, 3);
                INSERT INTO text_data VALUES
                    (77, 30134, 'Mejiro Ramonu'),
                    (77, 30137, 'Progenitors and Guides');
                "#,
            )
            .unwrap();
        let character_names = BTreeMap::from([
            (1086, "Mejiro Ramonu".to_string()),
            (9040, "Darley Arabian".to_string()),
        ]);

        let names = super::load_support_card_names(&connection, &character_names, &BTreeMap::new())
            .unwrap();

        assert_eq!(names.get(&30134).map(String::as_str), Some("Mejiro Ramonu"));
        assert_eq!(
            names.get(&30137).map(String::as_str),
            Some("Progenitors and Guides")
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn annotatePreliminaryChangesKeepsEveryPreliminaryBannerAndRecordsDiffs() {
        let mut base_char = test_timeline_event(
            "banner-2023_30150",
            utc_date(2023, 2, 24, 3),
            utc_date(2026, 11, 28, 22),
            false,
        );
        base_char.gacha_id = Some(30150);
        base_char.pickup_card_ids = vec![105701];

        let mut base_support = test_timeline_event_with_type(
            "support-banner-2023_30151",
            BannerTimelineEventType::SupportCardBanner,
            utc_date(2023, 2, 24, 3),
            utc_date(2026, 11, 28, 22),
            false,
        );
        base_support.gacha_id = Some(30151);
        base_support.pickup_card_ids = vec![30134];

        let mut base_absorbed = test_timeline_event_with_type(
            "support-banner-2023_30155",
            BannerTimelineEventType::SupportCardBanner,
            utc_date(2023, 3, 20, 3),
            utc_date(2026, 12, 14, 22),
            false,
        );
        base_absorbed.gacha_id = Some(30155);
        base_absorbed.title = "Progenitors and Guides + 1 more".to_string();
        base_absorbed.pickup_card_ids = vec![30137, 20060];

        let mut prelim_char = base_char.clone();
        prelim_char.global_release_date = utc_date(2026, 12, 1, 22);
        prelim_char.is_preliminary = true;
        prelim_char.prediction.kind = PredictionKind::Preliminary;

        let mut prelim_support = base_support.clone();
        prelim_support.global_release_date = utc_date(2026, 12, 1, 22);
        prelim_support.is_preliminary = true;
        prelim_support.prediction.kind = PredictionKind::Preliminary;
        prelim_support.pickup_card_ids = vec![30134, 30137, 20060];
        prelim_support.preliminary_changes = Some(super::PreliminaryEventChanges {
            estimated_release_date: None,
            estimated_end_date: None,
            release_date_shift_days: None,
            estimated_duration_days: None,
            added_pickup_card_ids: Vec::new(),
            removed_pickup_card_ids: Vec::new(),
            merged_events: vec![super::PreliminaryMergedEvent {
                event_id: String::new(),
                gacha_id: 30155,
                title: String::new(),
                estimated_release_date: prelim_support.global_release_date,
                pickup_card_ids: Vec::new(),
            }],
            preliminary_free_pulls: None,
        });

        let empty_calc = super::TimelineCalculation {
            jp_launch_date: utc_date(2021, 2, 24, 0),
            global_launch_date: utc_date(2025, 6, 26, 0),
            fallback_acceleration_rate: 1.6,
            observed_acceleration_rate: 1.6,
            confirmed_anchor_count: 0,
            character_banner_month_count_likelihoods: Vec::new(),
            character_banner_gap_likelihoods: Vec::new(),
            character_banner_weekday_likelihoods: Vec::new(),
            character_banner_month_day_likelihoods: Vec::new(),
            event_type_calendar_likelihoods: Vec::new(),
            latest_closed_global_month: None,
            unconfirmed_schedule_floor: None,
            latest_confirmed_jp_date: None,
            latest_confirmed_global_date: None,
        };
        let baseline = super::BannerTimeline {
            version: super::TIMELINE_ALGORITHM_VERSION,
            calculation: empty_calc.clone(),
            anniversaries: Vec::new(),
            card_names: BTreeMap::new(),
            events: vec![base_char, base_support, base_absorbed],
            preliminary: None,
        };
        let mut preliminary = super::BannerTimeline {
            version: super::TIMELINE_ALGORITHM_VERSION,
            calculation: empty_calc,
            anniversaries: Vec::new(),
            card_names: BTreeMap::new(),
            events: vec![prelim_char, prelim_support],
            preliminary: None,
        };

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let meta = crate::master_fetch::EarlyMasterMeta {
            resource_version: "10008800".to_string(),
            live_resource_version: "10008790".to_string(),
            detected_at: "2026-11-24T19:35:00Z".to_string(),
            last_modified: None,
        };
        let early = super::PreliminaryMasterInput {
            connection: &conn,
            meta: &meta,
            character_banners: Vec::new(),
            support_banners: Vec::new(),
            paid_banners: Vec::new(),
            free_pulls: BTreeMap::from([(30151, 120)]),
            names: crate::jp_names::NameBook::default(),
        };

        super::annotatePreliminaryChanges(&baseline, &mut preliminary, &early);

        // Every preliminary-confirmed banner stays flagged and records any date shift.
        assert!(preliminary.events[0].is_preliminary);
        assert_eq!(
            preliminary.events[0].prediction.kind,
            PredictionKind::Preliminary
        );
        let char_changes = preliminary.events[0]
            .preliminary_changes
            .as_ref()
            .expect("shifted preliminary banner should record date change");
        assert_eq!(char_changes.release_date_shift_days, Some(3));
        assert!(char_changes.merged_events.is_empty());

        // Merged support banner stays Preliminary with full diff metadata.
        assert!(preliminary.events[1].is_preliminary);
        let changes = preliminary.events[1]
            .preliminary_changes
            .as_ref()
            .expect("changed banner should keep preliminary_changes");
        assert_eq!(changes.added_pickup_card_ids, vec![30137, 20060]);
        assert_eq!(changes.merged_events.len(), 1);
        assert_eq!(changes.preliminary_free_pulls, Some(120));

        let summary = preliminary
            .preliminary
            .as_ref()
            .expect("preliminary banners should populate top-level summary");
        assert_eq!(
            summary.event_ids,
            vec!["banner-2023_30150", "support-banner-2023_30151"]
        );
        assert_eq!(summary.merged_event_ids, vec!["support-banner-2023_30155"]);
    }

    #[allow(non_snake_case)]
    #[test]
    fn confirmedDatesCsvParsesFormatsEndDatesAndHides() {
        let rows = super::parseConfirmedBannerDates(
            r#"
            # type,key,date[,end]
            character,2022_30100.png,2026-06-18,2026-06-28
            support,2022_30101.webp,2026-06-18
            paid,50003,2025-11-03T22:00:00Z
            story,03_brand_new_friend_banner.png,2025-07-16
            champions,14,2026-06-21
            legend,legend_race_12,2026-06-07
            campaign,209.webp,2026-11-10
            uma_sanpo,2023-04-01,2026-11-15
            league_of_heroes,2023-05-12,2026-08-15
            loh,0,2026-08-16
            masters,01,2026-09-01
            factor_research,news-event-factor-research-2023-06-01,2026-10-01
            anniversary,1,2025-10-26
            character,2022_30130.webp,hidden
            -support,30131,2026-07-02,2026-07-12
            "#,
        )
        .expect("valid confirmed CSV should parse");

        assert_eq!(rows.len(), 15);
        assert_eq!(rows[0].kind, super::ConfirmedCsvKind::Character);
        assert_eq!(rows[0].key, "30100");
        assert_eq!(rows[0].global_date, Some(utc_date(2026, 6, 18, 22)));
        assert_eq!(rows[0].global_end_date, Some(utc_date(2026, 6, 28, 22)));
        assert_eq!(rows[2].kind, super::ConfirmedCsvKind::Paid);
        assert_eq!(rows[2].global_date, Some(utc_date(2025, 11, 3, 22)));
        assert_eq!(rows[4].key, "champions_meeting_14");
        assert_eq!(rows[5].key, "legend_race_12");
        assert_eq!(rows[6].key, "209");
        assert_eq!(rows[7].key, "uma-sanpo-2023-04-01");
        assert_eq!(rows[8].key, "league-of-heroes-2023-05-12");
        assert_eq!(rows[9].kind, super::ConfirmedCsvKind::LeagueOfHeroes);
        assert_eq!(rows[9].key, "league-of-heroes-0");
        assert_eq!(rows[10].kind, super::ConfirmedCsvKind::MastersChallenge);
        assert_eq!(rows[10].key, "masters-challenge-1");
        assert_eq!(rows[11].kind, super::ConfirmedCsvKind::FactorResearch);
        assert_eq!(rows[11].key, "factor-research-2023-06-01");
        assert_eq!(rows[12].key, "1");
        assert_eq!(rows[13].global_date, None);
        assert_eq!(rows[14].kind, super::ConfirmedCsvKind::Support);
        assert_eq!(rows[14].key, "30131");
        assert_eq!(rows[14].global_date, None);
        assert_eq!(rows[14].global_end_date, None);

        for invalid in [
            "character,30130",
            "character,30104,hidden,2026-07-12",
            "character,30104,2026-07-12,2026-07-02",
            "anniversary,1,2025-10-26,2025-11-10",
            "character,30104,2026-07-02,2026-07-12,2026-07-20",
            "champions,,2026-06-21",
            "league_of_heroes,,2026-08-15",
            "loh,-1,2026-08-15",
            "loh,league-of-heroes,2026-08-15",
            "loh,news-event-,2026-08-15",
            "campaign,.webp,2026-11-10",
        ] {
            assert!(
                super::parseConfirmedBannerDates(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[allow(non_snake_case)]
    #[test]
    fn confirmedDatesCsvPromotesPreliminaryAndRestoresSkippedBanners() {
        let mut lookup = empty_confirmed_date_lookup();
        lookup.character.insert(90002, utc_date(2026, 12, 1, 22));
        lookup.preliminary_characters.insert(90002);
        lookup.skipped_characters.insert(90004);
        lookup.absorbed_characters.insert(90004);
        lookup.merged_character_gachas.insert(90002, vec![90004]);
        lookup.support.insert(90003, utc_date(2026, 11, 20, 22));
        lookup.anniversary.insert(4, utc_date(2026, 11, 20, 22));
        lookup.preliminary_anniversary.insert(4);

        super::applyConfirmedDatesCsv(
            &mut lookup,
            r#"
            character,90002,2026-12-03,2026-12-13
            character,90004,2026-12-10
            -support,90003
            anniversary,4,2026-11-26
            "#,
            &[],
        )
        .expect("CSV overrides should apply");

        let banner = test_timeline_character_banner(90002, vec![100101]);
        let event = super::character_event(&banner, &BTreeMap::new(), &lookup, &[], 1.0);
        assert!(event.is_confirmed);
        assert!(!event.is_preliminary);
        assert_eq!(event.prediction.kind, PredictionKind::Confirmed);
        assert_eq!(event.global_release_date, utc_date(2026, 12, 3, 22));
        assert_eq!(event.estimated_end_date, utc_date(2026, 12, 13, 22));
        assert_eq!(event.banner_duration_days, 10);
        assert_eq!(latest_closed_global_month(&lookup), Some((2026, 12)));

        assert!(!lookup.skipped_characters.contains(&90004));
        assert!(!lookup.absorbed_characters.contains(&90004));
        assert!(!lookup.merged_character_gachas.contains_key(&90002));
        assert!(lookup.isHiddenBanner(super::ConfirmedCsvKind::Support, 90003));
        assert!(!lookup.support.contains_key(&90003));
        assert!(!lookup.preliminary_anniversary.contains(&4));
        assert_eq!(
            lookup.anniversary.get(&4),
            Some(&utc_date(2026, 11, 26, 22))
        );

        // A later row without an end date falls back to the projected end.
        super::applyConfirmedDatesCsv(&mut lookup, "character,90002,2026-12-03\n", &[])
            .expect("second CSV row should apply");
        let event = super::character_event(&banner, &BTreeMap::new(), &lookup, &[], 1.0);
        assert_eq!(event.banner_duration_days, 6);
        assert_eq!(event.estimated_end_date, utc_date(2026, 12, 10, 22));
    }

    #[allow(non_snake_case)]
    #[test]
    fn confirmedDatesCsvOverridesNewsAndCampaignEvents() {
        let mut lookup = empty_confirmed_date_lookup();
        lookup.campaign.insert(
            "uma-sanpo-2023-04-01".to_string(),
            utc_date(2026, 11, 1, 22),
        );
        lookup
            .preliminary_campaign
            .insert("uma-sanpo-2023-04-01".to_string());

        super::applyConfirmedDatesCsv(
            &mut lookup,
            r#"
            uma_sanpo,2023-04-01,2026-11-15,2026-11-25
            campaign,209,2026-11-10,2026-11-20
            "#,
            &[],
        )
        .expect("campaign/news CSV should apply");

        let news_event = crate::generators::jp_events::NewsTimelineEvent {
            key: "uma-sanpo-2023-04-01".to_string(),
            kind: crate::generators::jp_events::NewsTimelineKind::UmaSanpo,
            title: "Let's Go! Uma Outing!".to_string(),
            start_at: utc_date(2023, 4, 1, 3),
            end_at: utc_date(2023, 4, 10, 3),
            image_url: None,
            description: None,
            source_post_id: 999_999,
        };
        let emitted_news = super::news_timeline_event(
            &news_event,
            &lookup,
            &[],
            &FamilyAdjustmentModels {
                models: BTreeMap::new(),
            },
            1.0,
        );
        assert!(emitted_news.is_confirmed);
        assert!(!emitted_news.is_preliminary);
        assert_eq!(emitted_news.global_release_date, utc_date(2026, 11, 15, 22));
        assert_eq!(emitted_news.estimated_end_date, utc_date(2026, 11, 25, 22));

        let campaign = TimelineCampaign {
            campaign_id: 209,
            jp_mission_event_id: None,
            global_mission_event_id: None,
            jp_title: None,
            mission_fingerprint: None,
            image: "209.webp".to_string(),
            start_at: utc_date(2023, 2, 1, 3),
            end_at: utc_date(2023, 2, 14, 3),
            title: Some("Special Missions".to_string()),
            description: None,
            image_url: None,
            image_path: None,
            source_post_id: None,
            confirmed_global_start: Some(utc_date(2026, 11, 1, 22)),
            confirmed_global_end: Some(utc_date(2026, 11, 5, 22)),
        };
        let emitted_campaign = super::campaign_event(
            &campaign,
            &lookup,
            &[],
            &FamilyAdjustmentModels {
                models: BTreeMap::new(),
            },
            1.0,
        );
        assert!(emitted_campaign.is_confirmed);
        assert_eq!(
            emitted_campaign.global_release_date,
            utc_date(2026, 11, 10, 22)
        );
        assert_eq!(
            emitted_campaign.estimated_end_date,
            utc_date(2026, 11, 20, 22)
        );

        super::applyConfirmedDatesCsv(&mut lookup, "-uma_sanpo,2023-04-01\n-campaign,209\n", &[])
            .expect("hide rows should apply");
        assert!(lookup.isHiddenNewsEvent(&news_event));
        assert!(lookup.isHiddenCampaign(&campaign));
    }

    #[allow(non_snake_case)]
    #[test]
    fn confirmedDatesCsvResolvesNumericIndicesForNewsEvents() {
        let loh_first = crate::generators::jp_events::NewsTimelineEvent {
            key: "league-of-heroes-2023-05-16".to_string(),
            kind: crate::generators::jp_events::NewsTimelineKind::LeagueOfHeroes,
            title: "League of Heroes".to_string(),
            start_at: utc_date(2023, 5, 16, 3),
            end_at: utc_date(2023, 5, 22, 3),
            image_url: None,
            description: None,
            source_post_id: 1001,
        };
        let loh_second = crate::generators::jp_events::NewsTimelineEvent {
            key: "league-of-heroes-2023-08-22".to_string(),
            kind: crate::generators::jp_events::NewsTimelineKind::LeagueOfHeroes,
            title: "League of Heroes".to_string(),
            start_at: utc_date(2023, 8, 22, 3),
            end_at: utc_date(2023, 8, 28, 3),
            image_url: None,
            description: None,
            source_post_id: 1002,
        };
        let uma_sanpo_first = crate::generators::jp_events::NewsTimelineEvent {
            key: "uma-sanpo-2023-04-01".to_string(),
            kind: crate::generators::jp_events::NewsTimelineKind::UmaSanpo,
            title: "Let's Go! Uma Outing!".to_string(),
            start_at: utc_date(2023, 4, 1, 3),
            end_at: utc_date(2023, 4, 10, 3),
            image_url: None,
            description: None,
            source_post_id: 1003,
        };
        let masters_first = crate::generators::jp_events::NewsTimelineEvent {
            key: "masters-challenge-2023-10-12".to_string(),
            kind: crate::generators::jp_events::NewsTimelineKind::MastersChallenge,
            title: "Masters Challenge".to_string(),
            start_at: utc_date(2023, 10, 12, 3),
            end_at: utc_date(2024, 1, 10, 3),
            image_url: None,
            description: None,
            source_post_id: 1004,
        };
        // Deliberately pass LoH out of chronological order to verify per-family sorting.
        let news_events = vec![
            loh_second.clone(),
            masters_first.clone(),
            uma_sanpo_first.clone(),
            loh_first.clone(),
        ];

        let mut lookup = empty_confirmed_date_lookup();
        lookup.campaign.insert(
            "uma-sanpo-2023-04-01".to_string(),
            utc_date(2026, 11, 1, 22),
        );
        lookup
            .preliminary_campaign
            .insert("uma-sanpo-2023-04-01".to_string());

        super::applyConfirmedDatesCsv(
            &mut lookup,
            r#"
            loh,0,2027-01-15,2027-01-21
            league_of_heroes,league-of-heroes-1,2027-03-10
            uma_sanpo,0,2026-11-15,2026-11-25
            masters,0,2027-02-01
            loh,99,2027-09-01
            "#,
            &news_events,
        )
        .expect("numeric news CSV rows should apply");

        let empty_models = FamilyAdjustmentModels {
            models: BTreeMap::new(),
        };
        let emitted_loh_first =
            super::news_timeline_event(&loh_first, &lookup, &[], &empty_models, 1.0);
        assert_eq!(
            emitted_loh_first.id,
            "news-event-league-of-heroes-2023-05-16"
        );
        assert!(emitted_loh_first.is_confirmed);
        assert!(!emitted_loh_first.is_preliminary);
        assert_eq!(
            emitted_loh_first.global_release_date,
            utc_date(2027, 1, 15, 22)
        );
        assert_eq!(
            emitted_loh_first.estimated_end_date,
            utc_date(2027, 1, 21, 22)
        );

        let emitted_loh_second =
            super::news_timeline_event(&loh_second, &lookup, &[], &empty_models, 1.0);
        assert_eq!(
            emitted_loh_second.id,
            "news-event-league-of-heroes-2023-08-22"
        );
        assert!(emitted_loh_second.is_confirmed);
        assert_eq!(
            emitted_loh_second.global_release_date,
            utc_date(2027, 3, 10, 22)
        );

        let emitted_uma_sanpo =
            super::news_timeline_event(&uma_sanpo_first, &lookup, &[], &empty_models, 1.0);
        assert!(emitted_uma_sanpo.is_confirmed);
        assert!(!emitted_uma_sanpo.is_preliminary);
        assert_eq!(
            emitted_uma_sanpo.global_release_date,
            utc_date(2026, 11, 15, 22)
        );
        assert_eq!(
            emitted_uma_sanpo.estimated_end_date,
            utc_date(2026, 11, 25, 22)
        );

        let emitted_masters =
            super::news_timeline_event(&masters_first, &lookup, &[], &empty_models, 1.0);
        assert!(emitted_masters.is_confirmed);
        assert_eq!(
            emitted_masters.global_release_date,
            utc_date(2027, 2, 1, 22)
        );

        // Date-keyed and index-keyed rows target the same canonical event key.
        super::applyConfirmedDatesCsv(
            &mut lookup,
            "loh,2023-05-16,2027-01-16\n-loh,1\n-uma_sanpo,0\n",
            &news_events,
        )
        .expect("follow-up overrides and hides should apply");

        let updated_loh_first =
            super::news_timeline_event(&loh_first, &lookup, &[], &empty_models, 1.0);
        assert_eq!(
            updated_loh_first.global_release_date,
            utc_date(2027, 1, 16, 22)
        );
        assert_eq!(
            updated_loh_first.estimated_end_date,
            utc_date(2027, 1, 22, 22)
        );
        assert!(!lookup.isHiddenNewsEvent(&loh_first));
        assert!(lookup.isHiddenNewsEvent(&loh_second));
        assert!(lookup.isHiddenNewsEvent(&uma_sanpo_first));
    }

    fn assert_webp_reference(image: &str) {
        assert!(
            image.ends_with(".webp"),
            "expected timeline image reference to use .webp: {image}"
        );
        assert!(
            !image.to_ascii_lowercase().ends_with(".png"),
            "timeline image reference still uses .png: {image}"
        );
    }
}
