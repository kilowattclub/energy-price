use std::sync::{Arc, Mutex};

use chrono::{Duration, TimeZone};

use super::*;

type RequestedRange = Arc<Mutex<Option<(DateTime<Utc>, DateTime<Utc>)>>>;

struct MockSource(RequestedRange);

impl ImportSource for MockSource {
    fn fetch(
        &self,
        _product: &str,
        _tariff: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<ImportSlot>, ImportError> {
        self.0.lock().unwrap().replace((from, to));
        let mut slots = (0..48)
            .rev()
            .map(|index| ImportSlot {
                start: from + Duration::minutes(index * 30),
                price_p_per_kwh: index as f64,
            })
            .collect::<Vec<_>>();
        slots.push(slots[0]);
        Ok(slots)
    }
}

#[test]
fn returns_the_exact_requested_utc_day_sorted_and_deduplicated() {
    let requested = Arc::new(Mutex::new(None));
    let client = OctopusImports {
        cfg: MarketConfig::default(),
        source: Box::new(MockSource(Arc::clone(&requested))),
    };
    let start = Utc.with_ymd_and_hms(2026, 8, 27, 0, 0, 0).unwrap();
    let end = start + Duration::hours(24);

    let slots = client.get_slots(start, end).unwrap();

    assert_eq!(*requested.lock().unwrap(), Some((start, end)));
    assert_eq!(slots.len(), 48);
    assert_eq!(slots.first().unwrap().start, start);
    assert_eq!(slots.last().unwrap().start, end - Duration::minutes(30));
}

fn row(from: &str, to: Option<&str>, price: f64) -> ResponseSlot {
    ResponseSlot {
        valid_from: from.parse().unwrap(),
        valid_to: to.map(|to| to.parse().unwrap()),
        value_inc_vat: price,
    }
}

#[test]
fn expands_time_of_use_windows_into_half_hours() {
    // Octopus Go publishes one row per rate window, newest first.
    let rows = vec![
        row(
            "2026-12-05T05:30:00Z",
            Some("2026-12-06T00:30:00Z"),
            33.3215,
        ),
        row("2026-12-05T00:30:00Z", Some("2026-12-05T05:30:00Z"), 9.4),
        row(
            "2026-12-04T05:30:00Z",
            Some("2026-12-05T00:30:00Z"),
            33.3215,
        ),
    ];
    let from = Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).unwrap();
    let to = from + Duration::days(2);

    let mut slots = rate_slots(rows, from, to);
    slots.sort_by_key(|slot| slot.start);

    assert_eq!(slots.len(), 49);
    assert_eq!(slots[0].start, from);
    assert_eq!(slots[0].price_p_per_kwh, 33.3215);
    assert_eq!(slots[1].price_p_per_kwh, 9.4);
    assert_eq!(slots[10].price_p_per_kwh, 9.4);
    assert_eq!(slots[11].start, from + Duration::minutes(330));
    assert_eq!(slots[11].price_p_per_kwh, 33.3215);
    assert_eq!(
        slots.last().unwrap().start,
        Utc.with_ymd_and_hms(2026, 12, 6, 0, 0, 0).unwrap()
    );
}

#[test]
fn keeps_agile_half_hour_rows_unchanged() {
    let rows = vec![
        row("2026-12-05T00:30:00Z", Some("2026-12-05T01:00:00Z"), 12.0),
        row("2026-12-05T00:00:00Z", Some("2026-12-05T00:30:00Z"), -1.5),
    ];
    let from = Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).unwrap();

    let slots = rate_slots(rows, from, from + Duration::days(1));

    assert_eq!(
        slots,
        vec![
            ImportSlot {
                start: from + Duration::minutes(30),
                price_p_per_kwh: 12.0
            },
            ImportSlot {
                start: from,
                price_p_per_kwh: -1.5
            },
        ]
    );
}

#[test]
fn caps_an_open_ended_rate_at_the_requested_range() {
    let from = Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).unwrap();

    let slots = rate_slots(
        vec![row("2026-11-01T00:00:00Z", None, 26.0)],
        from,
        from + Duration::hours(2),
    );

    assert_eq!(slots.len(), 4);
    assert!(slots.iter().all(|slot| slot.price_p_per_kwh == 26.0));
}

/// Serves Octopus Go as Octopus publishes it: rows only to the end of the
/// current day rate.
struct GoSource(Vec<(&'static str, &'static str, f64)>);

impl ImportSource for GoSource {
    fn fetch(
        &self,
        _product: &str,
        _tariff: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<ImportSlot>, ImportError> {
        let rows = self
            .0
            .iter()
            .map(|(start, end, price)| row(start, Some(end), *price))
            .collect();
        Ok(rate_slots(rows, from, to))
    }
}

fn go_client(product: &str, rows: Vec<(&'static str, &'static str, f64)>) -> OctopusImports {
    OctopusImports {
        cfg: MarketConfig {
            import_product: product.into(),
            ..MarketConfig::default()
        },
        source: Box::new(GoSource(rows)),
    }
}

fn price_at(slots: &[ImportSlot], at: &str) -> Option<f64> {
    let at = at.parse::<DateTime<Utc>>().unwrap();
    slots
        .iter()
        .find(|slot| slot.start == at)
        .map(|slot| slot.price_p_per_kwh)
}

const GO_DECEMBER: [(&str, &str, f64); 3] = [
    ("2026-12-05T05:30:00Z", "2026-12-06T00:30:00Z", 33.3215),
    ("2026-12-05T00:30:00Z", "2026-12-05T05:30:00Z", 9.4),
    ("2026-12-04T05:30:00Z", "2026-12-05T00:30:00Z", 33.3215),
];

#[test]
fn repeats_go_rates_past_the_last_published_window() {
    let client = go_client("GO-VAR-22-10-14", GO_DECEMBER.to_vec());
    let start = Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).unwrap();

    let slots = client.get_slots(start, start + Duration::days(2)).unwrap();

    assert_eq!(slots.len(), 96);
    assert!(slots
        .windows(2)
        .all(|pair| pair[1].start - pair[0].start == Duration::minutes(30)));
    assert_eq!(price_at(&slots, "2026-12-06T00:00:00Z"), Some(33.3215));
    assert_eq!(price_at(&slots, "2026-12-06T00:30:00Z"), Some(9.4));
    assert_eq!(price_at(&slots, "2026-12-06T05:00:00Z"), Some(9.4));
    assert_eq!(price_at(&slots, "2026-12-06T05:30:00Z"), Some(33.3215));
    assert_eq!(price_at(&slots, "2026-12-06T23:30:00Z"), Some(33.3215));
}

#[test]
fn repeated_go_rates_follow_uk_time_when_the_clocks_change() {
    // The cheap window is 00:30-05:30 UK time: 23:30-04:30 UTC in summer time,
    // and on 25 October 2026 the clocks go back at 02:00.
    let client = go_client(
        "GO-VAR-22-10-14",
        vec![
            ("2026-10-25T05:30:00Z", "2026-10-26T00:30:00Z", 33.3215),
            ("2026-10-24T23:30:00Z", "2026-10-25T05:30:00Z", 9.4),
            ("2026-10-24T04:30:00Z", "2026-10-24T23:30:00Z", 33.3215),
        ],
    );
    let start = Utc.with_ymd_and_hms(2026, 10, 24, 23, 0, 0).unwrap();

    let slots = client.get_slots(start, start + Duration::days(2)).unwrap();

    assert_eq!(price_at(&slots, "2026-10-26T00:00:00Z"), Some(33.3215));
    assert_eq!(price_at(&slots, "2026-10-26T00:30:00Z"), Some(9.4));
    assert_eq!(price_at(&slots, "2026-10-26T05:00:00Z"), Some(9.4));
    assert_eq!(price_at(&slots, "2026-10-26T05:30:00Z"), Some(33.3215));
}

#[test]
fn never_guesses_agile_prices_octopus_has_not_published() {
    let client = go_client("AGILE-24-10-01", GO_DECEMBER.to_vec());
    let start = Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).unwrap();

    let slots = client.get_slots(start, start + Duration::days(2)).unwrap();

    assert_eq!(slots.len(), 49);
    assert_eq!(price_at(&slots, "2026-12-06T00:30:00Z"), None);
}
