//! Calendar invariants around every offset transition of every time zone.

use ghusage_core::time::{DayIndex, Granularity, Period, Zone, bucket_key, buckets};
use jiff::{SignedDuration, Timestamp, ToSpan, civil::Date};

const GRANULARITIES: [Granularity; 4] = [
    Granularity::Day,
    Granularity::Week,
    Granularity::Month,
    Granularity::Year,
];

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn assert_partition(zone: &Zone, period: Period, gran: Granularity) {
    let name = zone.name();
    let b = buckets(period, zone, gran);
    assert_eq!(b.first().map(|b| b.start), Some(period.start), "{name}");
    assert_eq!(b.last().map(|b| b.end), Some(period.end), "{name}");
    for bucket in &b {
        assert!(bucket.start < bucket.end, "{bucket:?} in {name}");
        assert_eq!(
            bucket_key(bucket.start, zone, gran),
            bucket.key,
            "{name} {gran:?}"
        );
        let last = bucket.end - SignedDuration::from_nanos(1);
        assert_eq!(bucket_key(last, zone, gran), bucket.key, "{name} {gran:?}");
    }
    for pair in b.windows(2) {
        assert_eq!(pair[0].end, pair[1].start, "{name} {gran:?}");
        assert!(pair[0].key < pair[1].key, "{name} {gran:?}");
    }
}

fn check_around(zone: &Zone, transition: Timestamp) {
    let name = zone.name();
    let date = zone.0.to_datetime(transition).date();
    let days: Vec<Date> = (-2..=3)
        .map(|n| date.checked_add(n.days()).unwrap())
        .collect();
    let starts: Vec<Timestamp> = days.iter().map(|&d| zone.start_of_day(d)).collect();

    for (pair, day) in starts.windows(2).zip(&days) {
        // A day the zone skipped entirely (Pacific/Apia, 2011-12-30) is empty:
        // it starts where the next one does, so the order cannot be strict.
        let skipped = zone.0.to_datetime(pair[0]).date() > *day;
        assert!(
            pair[0] < pair[1] || (skipped && pair[0] == pair[1]),
            "{day} in {name}: {} then {}",
            pair[0],
            pair[1]
        );
    }

    let period = Period::new(starts[1], starts[4]).unwrap();
    let index = DayIndex::new(zone, period);
    let one_ns = SignedDuration::from_nanos(1);
    let hour = SignedDuration::from_hours(1);
    for &at in starts.iter().chain([&transition]) {
        for t in [at - hour, at - one_ns, at, at + one_ns, at + hour] {
            assert_eq!(index.local_date(t), zone.local_date(t), "{t} in {name}");
        }
    }

    let unaligned = Period::new(transition - hour, transition + hour).unwrap();
    for gran in GRANULARITIES {
        assert_partition(zone, period, gran);
        assert_partition(zone, unaligned, gran);
    }
}

#[test]
fn calendar_invariants_hold_around_every_transition_of_every_zone() {
    let range = Period::new(utc("1970-01-01T00:00:00Z"), utc("2101-01-01T00:00:00Z")).unwrap();
    let names: Vec<String> = jiff::tz::db()
        .available()
        .map(|name| name.to_string())
        .collect();
    assert!(names.len() > 300, "only {} zones", names.len());
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        for chunk in names.chunks(names.len().div_ceil(threads)) {
            scope.spawn(move || {
                for name in chunk {
                    let zone = Zone::parse(name).unwrap();
                    for gran in GRANULARITIES {
                        if gran != Granularity::Day {
                            assert_partition(&zone, range, gran);
                        }
                    }
                    zone.0
                        .following(range.start)
                        .map(|transition| transition.timestamp())
                        .take_while(|&t| t < range.end)
                        .for_each(|t| check_around(&zone, t));
                }
            });
        }
    });
}
