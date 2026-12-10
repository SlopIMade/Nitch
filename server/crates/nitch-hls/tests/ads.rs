//! Ad detection and the output timeline, against playlists recorded in spike S1
//! (sanitized with scripts/sanitize-playlist.py).

use nitch_hls::media::{MediaPlaylist, parse_media};
use nitch_hls::time::{format_pdt, parse_pdt};
use nitch_hls::timeline::{Origin, Slates, Timeline};
use url::Url;

/// An `embed` ad break on tarik: two 30.235 s ads (32 ad segments) in the middle of live segments.
const EMBED: [&str; 6] = [
    include_str!("fixtures/embed-1-before-ad.m3u8"),
    include_str!("fixtures/embed-2-ad-start.m3u8"),
    include_str!("fixtures/embed-3-mid-ad.m3u8"),
    include_str!("fixtures/embed-4-ad-last-segment.m3u8"),
    include_str!("fixtures/embed-5-live-again.m3u8"),
    include_str!("fixtures/embed-6-after-ad.m3u8"),
];
const SLATES: Slates = Slates { ts: "/hls/slate.ts", fmp4_init: "/hls/slate-init.mp4", fmp4: "/hls/slate.m4s" };

fn base() -> Url {
    Url::parse("https://cdn.example/playlist.m3u8").unwrap()
}

fn parse(text: &str) -> MediaPlaylist {
    parse_media(text, &base()).unwrap()
}

/// A live-only playlist in the backup's style: same 2 s grid, different URLs.
fn backup_like(primary: &MediaPlaylist) -> MediaPlaylist {
    let first = primary.segments.first().unwrap().pdt.unwrap();
    let edge = primary.edge().unwrap();
    let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:1\n".to_string();
    let mut t = first;
    while t + 2000 <= edge {
        text += &format!("#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:2.000,live\nhttps://backup.example/{t}.ts\n", format_pdt(t));
        t += 2000;
    }
    parse(&text)
}

fn header(playlist: &str, tag: &str) -> u64 {
    playlist.lines().find_map(|l| l.strip_prefix(tag)?.parse().ok()).unwrap()
}

#[test]
fn detects_ad_segments_by_title_and_daterange() {
    let pl = parse(EMBED[1]);
    let titled = pl.segments.iter().filter(|s| s.title.starts_with("Amazon")).count();
    assert_eq!(titled, 3);
    assert_eq!(pl.segments.iter().filter(|s| s.ad).count(), titled);
    assert!(pl.has_ads());
    // Two 30 s ads; only the first is announced yet, but it carries the block's length (60 s).
    let start = parse_pdt("2026-11-02T20:00:31.787Z").unwrap();
    assert_eq!(pl.ad_break_until(), Some(start + 60_000));
}

/// A playlist of `count` 2 s segments from `start`, all ads or all live, optionally fMP4.
fn grid_playlist(start: i64, count: i64, ad: bool, fmp4: bool, host: &str) -> MediaPlaylist {
    let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n".to_string();
    if fmp4 {
        text += &format!("#EXT-X-MAP:URI=\"https://{host}/init.mp4\"\n");
    }
    let title = if ad { "Amazon|1" } else { "live" };
    for i in 0..count {
        let t = start + i * 2000;
        text += &format!("#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:2.000,{title}\nhttps://{host}/{t}.m4s\n", format_pdt(t));
    }
    parse(&text)
}

#[test]
fn live_on_another_time_grid_ends_the_slates() {
    // The primary is in its preroll on the ads' time grid; an ad-free backup has the live stream
    // on a grid 1.7 s off. No slate fits before its next segment; it must be taken, not waited for.
    let start = parse_pdt("2026-11-06T21:01:28.531Z").unwrap();
    let primary = grid_playlist(start, 15, true, false, "primary.example");
    let backup = grid_playlist(start + 1700, 14, false, false, "backup.example");
    let mut tl = Timeline::new();
    tl.update_at(0, &primary, &[Some(&backup)], Some(start + 32_000));
    let out = tl.render(0, &SLATES);
    let live = out.lines().filter(|l| l.ends_with(",live")).count();
    assert!(live >= 13, "the backup's live segments fill the break:\n{out}");
    assert_eq!(tl.last_origin(), Some(Origin::Backup(0)));
}

#[test]
fn a_lower_quality_substitute_is_set_apart_by_discontinuities() {
    // Live, then 3 segments of ads covered by a 360p substitute, then live again.
    let start = parse_pdt("2026-11-06T21:01:30.000Z").unwrap();
    let mut primary = grid_playlist(start, 9, false, true, "primary.example");
    for s in &mut primary.segments[3..6] {
        s.ad = true;
    }
    let mut low = grid_playlist(start, 9, false, true, "low.example");
    low.substitute = true;
    let mut tl = Timeline::new();
    tl.update(0, &primary, &[Some(&low)]);
    let out = tl.render(0, &SLATES);
    let body: Vec<&str> = out.lines().skip_while(|l| !l.starts_with("#EXT-X-MAP")).collect();
    let uris: Vec<&str> = body.iter().copied().filter(|l| l.starts_with("https://")).collect();
    assert_eq!(uris.iter().filter(|u| u.contains("low.example")).count(), 3, "{out}");
    // One discontinuity into the substitute and one back, each with its own init segment.
    assert_eq!(body.iter().filter(|l| **l == "#EXT-X-DISCONTINUITY").count(), 2, "{out}");
    assert_eq!(body.iter().filter(|l| l.starts_with("#EXT-X-MAP")).count(), 3, "{out}");
    assert!(!tl.last_substitute());
}

#[test]
fn the_primary_takes_over_at_once_after_the_ad() {
    // A preroll covered by a 360p substitute on a grid 0.5 s off; then the primary's live stream
    // resumes. It must take over right away, not when the backups are no longer fetched.
    let start = parse_pdt("2026-11-06T21:20:32.000Z").unwrap();
    let mut tl = Timeline::new();
    let mut first_primary = None;
    for step in 0..30i64 {
        let edge_n = 3 + step; // segments so far
        // Primary: ads for the first 16 segments, live after.
        let mut primary = grid_playlist(start, edge_n.min(30), false, false, "primary.example");
        for (i, s) in primary.segments.iter_mut().enumerate() {
            s.ad = i < 16;
        }
        let mut low = grid_playlist(start + 500, edge_n.min(30), false, false, "low.example");
        low.substitute = true;
        tl.update(0, &primary, &[Some(&low)]);
        if first_primary.is_none() && tl.last_origin() == Some(Origin::Primary) {
            first_primary = Some(step);
        }
        assert_no_overlap(&tl.render(0, &SLATES));
    }
    // The primary's first live segment (index 16) is there from step 14 on.
    assert!(first_primary.is_some_and(|s| s <= 15), "took over at step {first_primary:?}");
    assert_eq!(tl.last_origin(), Some(Origin::Primary));
}

/// No entry starts before the previous one ends (beyond rounding): overlapping content puts more
/// media into the playlist than time passes, and a tile near the live edge falls behind for good.
fn assert_no_overlap(out: &str) {
    let mut prev_end: Option<i64> = None;
    let mut start = None;
    for line in out.lines() {
        if let Some(t) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            start = parse_pdt(t);
        } else if let Some(d) = line.strip_prefix("#EXTINF:") {
            let (s, d) = (start.unwrap(), (d.split(',').next().unwrap().parse::<f64>().unwrap() * 1000.0).round() as i64);
            if let Some(p) = prev_end {
                assert!(s >= p - 150, "overlap of {} ms:\n{out}", p - s);
            }
            prev_end = Some(s + d);
        }
    }
}

#[test]
fn slates_of_an_fmp4_stream_are_fmp4_from_the_first() {
    // A preroll on an fMP4 stream: no live segment yet, but the ads show the container.
    let start = parse_pdt("2026-11-06T21:01:28.531Z").unwrap();
    let primary = grid_playlist(start, 10, true, true, "primary.example");
    let mut tl = Timeline::new();
    tl.update_at(0, &primary, &[], Some(start + 30_000));
    let out = tl.render(0, &SLATES);
    assert!(out.contains("/hls/slate.m4s") && out.contains("/hls/slate-init.mp4"), "{out}");
    assert!(!out.contains("/hls/slate.ts"), "{out}");
}

#[test]
fn slates_keep_pace_with_the_wall_clock_during_an_ad() {
    // A preroll whose ad segments' timestamps stand still (seen live: half a minute): three ad
    // segments, the same playlist on every refresh, while real time goes on.
    let start = parse_pdt("2026-11-06T19:09:10.000Z").unwrap();
    let mut pl = parse(&live_playlist(start, 3, 2.0, 0));
    for s in &mut pl.segments {
        s.ad = true;
    }
    let slates = |tl: &Timeline| tl.render(0, &SLATES).lines().filter(|l| l.ends_with(",slate")).count();

    let mut by_clock = Timeline::new();
    let mut by_ads = Timeline::new();
    for step in 0..15 {
        let now = start + 10_000 + step * 2000;
        by_clock.update_at(0, &pl, &[], Some(now));
        by_ads.update(0, &pl, &[]);
    }
    // 38 s after the start, minus the live lag (6 s) and the grace (4 s): 14 slates of 2 s.
    assert_eq!(slates(&by_clock), 14);
    // Following the frozen ad timestamps alone, the output would have stood still.
    assert_eq!(slates(&by_ads), 1);
}

#[test]
fn announces_ad_before_its_segments() {
    // The DATERANGE arrives while all segments are still live (S1: ~4 s early).
    let pl = parse(include_str!("fixtures/pbp-early-daterange.m3u8"));
    assert!(pl.segments.iter().all(|s| !s.ad));
    assert!(pl.has_ads());
    let (ad_start, _) = pl.ad_ranges()[0];
    assert!(ad_start >= pl.edge().unwrap());
}

#[test]
fn parses_fmp4_init_segments() {
    let pl = parse(include_str!("fixtures/site-short-ad.m3u8"));
    assert!(pl.segments.iter().all(|s| s.map.is_some()));
    let first_ad = pl.segments.iter().position(|s| s.ad).unwrap();
    assert!(pl.segments[first_ad].discontinuity);
    assert_ne!(pl.segments[0].map, pl.segments[first_ad].map, "ads come with their own init segment");
}

/// The host of every segment in a rendered playlist, and whether a discontinuity precedes it.
fn segment_hosts(out: &str) -> Vec<(bool, String)> {
    let mut disc = false;
    let mut hosts = Vec::new();
    for line in out.lines() {
        if line == "#EXT-X-DISCONTINUITY" {
            disc = true;
        } else if let Some(rest) = line.strip_prefix("https://") {
            hosts.push((std::mem::take(&mut disc), rest.split('/').next().unwrap().to_string()));
        }
    }
    hosts
}

#[test]
fn backup_replaces_ads_seamlessly() {
    let mut tl = Timeline::new();
    let mut last_seq = 0;
    for (i, text) in EMBED.iter().enumerate() {
        let primary = parse(text);
        let backup = backup_like(&primary);
        tl.update(0, &primary, &[Some(&backup)]);
        let out = tl.render(0, &SLATES);
        assert!(!out.contains("Amazon"), "no ad segment in the output");
        assert!(!out.contains("slate"), "backup covers the whole break");
        // Another session can label the same segment differently (D38): a discontinuity at every
        // switch between primary and backup, and nowhere else.
        let hosts = segment_hosts(&out);
        for w in hosts.windows(2) {
            assert_eq!(w[1].0, w[0].1 != w[1].1, "discontinuity exactly at a switch:\n{out}");
        }
        if i == 2 {
            assert!(out.contains("https://backup.example/"), "mid-break the output plays the backup");
        }
        let seq = header(&out, "#EXT-X-MEDIA-SEQUENCE:");
        assert!(seq >= last_seq);
        last_seq = seq;
    }
    assert_eq!(tl.last_origin(), Some(Origin::Primary), "back on the primary after the break");
}

#[test]
fn second_backup_covers_where_the_first_is_in_an_ad() {
    // The first backup has its own ad during the first 30 s of the primary's break; the second
    // backup is live throughout. Expect: real stream everywhere, no slate.
    let ad_start = parse_pdt("2026-11-02T20:00:31.787Z").unwrap();
    let mut tl = Timeline::new();
    for text in EMBED {
        let primary = parse(text);
        let mut first = backup_like(&primary);
        for s in &mut first.segments {
            let p = s.pdt.unwrap();
            s.ad = (ad_start..ad_start + 30_000).contains(&p);
        }
        let second = parse(&backup_like(&primary).segments.iter().fold(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:1\n".to_string(),
            |acc, s| acc + &format!("#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:2.000,live\nhttps://backup2.example/{}.ts\n", format_pdt(s.pdt.unwrap()), s.pdt.unwrap()),
        ));
        tl.update(0, &primary, &[Some(&first), Some(&second)]);
        let out = tl.render(0, &SLATES);
        assert!(!out.contains("slate") && !out.contains("Amazon"), "only real stream content");
    }
    let since = tl.origins_since(ad_start);
    let (b0, b1) = (since.get(&Origin::Backup(0)).copied().unwrap_or(0), since.get(&Origin::Backup(1)).copied().unwrap_or(0));
    assert!((14..=16).contains(&b1), "second backup fills the first's ad: {since:?}");
    assert!(b0 >= 14, "first backup covers the rest of the break: {since:?}");
    assert_eq!(since.get(&Origin::Slate), None);
}

#[test]
fn slates_fill_an_ad_without_backup() {
    let mut tl = Timeline::new();
    let (mut last_seq, mut last_disc) = (0, 0);
    let mut slates_seen = std::collections::BTreeSet::new();
    for text in EMBED {
        tl.update(0, &parse(text), &[]);
        let out = tl.render(0, &SLATES);
        assert!(!out.contains("Amazon"));
        let (seq, disc) = (header(&out, "#EXT-X-MEDIA-SEQUENCE:"), header(&out, "#EXT-X-DISCONTINUITY-SEQUENCE:"));
        assert!(seq >= last_seq && disc >= last_disc, "numbering never goes backwards");
        (last_seq, last_disc) = (seq, disc);
        // Remember which entries were slates (by their media sequence number).
        let mut n = seq;
        for line in out.lines() {
            if line.starts_with("#EXTINF") {
                if line.ends_with(",slate") {
                    slates_seen.insert(n);
                }
                n += 1;
            }
        }
        // Every slate segment (and the first live one after them) starts with a discontinuity.
        let slates_here = out.matches("\n/hls/slate.ts").count();
        let discs = out.matches("#EXT-X-DISCONTINUITY\n").count();
        assert!(discs >= slates_here, "{discs} discontinuities for {slates_here} slates");
    }
    // 2 × 30.235 s of ads ≈ 30 slate segments of 2 s.
    assert!((29..=32).contains(&slates_seen.len()), "got {} slates", slates_seen.len());
    assert_eq!(tl.last_origin(), Some(Origin::Primary), "live again after the break");
}

#[test]
fn renditions_share_numbering() {
    let mut tl = Timeline::new();
    for text in EMBED {
        let other = text.replace("cdn.example", "cdn2.example");
        tl.update(0, &parse(text), &[]);
        tl.update(1, &parse(&other), &[]);
    }
    let (a, b) = (tl.render(0, &SLATES), tl.render(1, &SLATES));
    assert_eq!(header(&a, "#EXT-X-MEDIA-SEQUENCE:"), header(&b, "#EXT-X-MEDIA-SEQUENCE:"));
    let times = |p: &str| p.lines().filter(|l| l.starts_with("#EXT-X-PROGRAM-DATE-TIME")).map(str::to_string).collect::<Vec<_>>();
    assert_eq!(times(&a), times(&b));
    assert!(b.contains("cdn2.example") && !b.contains("https://cdn.example/seg"));
}

/// A regular live playlist: `count` segments of `dur` seconds from `start`.
fn live_playlist(start: i64, count: i64, dur: f64, first_seq: i64) -> String {
    let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:{first_seq}\n");
    for i in 0..count {
        let t = start + (i as f64 * dur * 1000.0).round() as i64;
        text += &format!("#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:{dur:.3},live\nhttps://cdn.example/{t}.ts\n", format_pdt(t));
    }
    text
}

#[test]
fn every_ad_segment_becomes_exactly_one_slate() {
    // Simulated ads on a clean 2 s grid: 15 of 60 segments are ads; refresh one segment at a time.
    for dur in [2.0, 1.985] {
        let start = parse_pdt("2026-11-02T22:55:00.000Z").unwrap();
        let mut tl = Timeline::new();
        let mut slates = std::collections::BTreeSet::new();
        let mut lives = std::collections::BTreeSet::new();
        for step in 0..60 {
            let first = (step - 13).max(0);
            let mut pl = parse(&live_playlist(start + (first as f64 * dur * 1000.0).round() as i64, step - first + 1, dur, first));
            for s in &mut pl.segments {
                s.ad = (30..45).contains(&(s.seq as i64));
            }
            tl.update(0, &pl, &[]);
            let out = tl.render(0, &SLATES);
            let mut seq = header(&out, "#EXT-X-MEDIA-SEQUENCE:");
            for line in out.lines().filter(|l| l.starts_with("#EXTINF")) {
                if line.ends_with(",slate") { slates.insert(seq) } else { lives.insert(seq) };
                seq += 1;
            }
        }
        assert_eq!(slates.len(), 15, "one slate per ad segment ({dur} s segments)");
        let all: Vec<u64> = slates.union(&lives).copied().collect();
        assert!(all.windows(2).all(|w| w[1] == w[0] + 1), "no hole in the numbering ({dur} s)");
    }
}

#[test]
fn without_slates_the_gap_is_skipped() {
    let mut tl = Timeline::with_slates(false);
    for text in EMBED {
        tl.update(0, &parse(text), &[]);
        let out = tl.render(0, &SLATES);
        assert!(!out.contains("slate") && !out.contains("Amazon"));
        assert!(!out.contains("#EXT-X-DISCONTINUITY
"), "live to live needs no discontinuity");
    }
    // The break (~60 s) is simply missing from the timeline, which ends live again.
    assert_eq!(tl.last_origin(), Some(Origin::Primary));
    assert!(tl.origins_since(0).get(&Origin::Slate).is_none());
}

/// A playlist of 2 s segments: (PROGRAM-DATE-TIME, URI, ad).
fn playlist_of(segments: &[(i64, String, bool)]) -> MediaPlaylist {
    let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n".to_string();
    for (pdt, uri, ad) in segments {
        let title = if *ad { "Amazon|1" } else { "live" };
        text += &format!("#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:2.000,{title}\n{uri}\n", format_pdt(*pdt));
    }
    parse(&text)
}

fn segment_uris(out: &str) -> Vec<&str> {
    out.lines().filter(|l| l.starts_with("https://")).collect()
}

#[test]
fn a_backup_is_aligned_by_a_segment_both_list() {
    // Seen on 2026-12-10: after a few ad breaks, the backup session labels the very same
    // segments 2.15 s earlier than the primary. The primary goes into an ad after segment 9; the
    // backup has the live stream throughout.
    let start = parse_pdt("2026-12-10T20:21:00.000Z").unwrap();
    let uri = |k: i64| format!("https://cdn.example/s{k}.ts");
    let primary = playlist_of(&(0..15).map(|k| (start + k * 2000, uri(k), k >= 10)).collect::<Vec<_>>());
    let backup = playlist_of(&(5..15).map(|k| (start + k * 2000 - 2150, uri(k), false)).collect::<Vec<_>>());
    let mut tl = Timeline::new();
    tl.update(0, &primary, &[Some(&backup)]);
    let out = tl.render(0, &SLATES);
    // Every segment exactly once, in order: none skipped, none twice.
    let expected: Vec<String> = (0..15).map(uri).collect();
    assert_eq!(segment_uris(&out), expected, "{out}");
    // The backup's segments go where the primary's would have been.
    assert!(out.contains(&format!("#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:2.000,live\n{}", format_pdt(start + 20_000), uri(10))), "{out}");
    assert_eq!(out.matches("#EXT-X-DISCONTINUITY\n").count(), 1, "one switch:\n{out}");
}

/// Recorded 2026-12-10 at the end of a 70 s midroll (sanitized with `--by-url`): the primary
/// (`site`, an hour old) and a backup (`embed`, a new session that got the same ad) list the very
/// same segments, but the backup labels them 2.15 s earlier.
const DRIFT_SITE: &str = include_str!("fixtures/drift-site-ad-end.m3u8");
const DRIFT_EMBED: &str = include_str!("fixtures/drift-embed-ad-end.m3u8");

#[test]
fn drifted_sessions_never_put_a_segment_in_twice() {
    let (site, embed) = (parse(DRIFT_SITE), parse(DRIFT_EMBED));
    let drift = site.segments.iter().filter(|s| !s.ad).find_map(|s| {
        let e = embed.segments.iter().find(|e| e.uri == s.uri)?;
        Some(s.pdt? - e.pdt?)
    });
    assert_eq!(drift, Some(2150), "the recording shows the drift");
    let ads: Vec<&str> = site.segments.iter().chain(&embed.segments).filter(|s| s.ad).map(|s| s.uri.as_str()).collect();
    for slates in [true, false] {
        let mut tl = Timeline::with_slates(slates);
        tl.update(0, &site, &[Some(&embed)]);
        let out = tl.render(0, &SLATES);
        let uris = segment_uris(&out);
        let unique: std::collections::HashSet<&&str> = uris.iter().collect();
        assert_eq!(unique.len(), uris.len(), "a segment twice (slates: {slates}):\n{out}");
        assert!(uris.iter().all(|u| !ads.contains(u)), "an ad segment (slates: {slates}):\n{out}");
        assert_eq!(uris.last(), site.segments.last().map(|s| s.uri.as_str()).as_ref(), "ends live on the primary");
        // The backup's segments go where the primary would have them (2.15 s later than the
        // backup says), and for the time the primary has its own segment, the backup's isn't
        // taken as well.
        let before = "#EXT-X-PROGRAM-DATE-TIME:2026-12-10T20:22:04.588Z\n#EXTINF:2.000,live\nhttps://cdn.example/seg-7cb8c557eb61.ts";
        assert!(out.contains(before), "slates: {slates}\n{out}");
        assert!(!out.contains("seg-5e87a0f4faee"), "slates: {slates}\n{out}");
    }
}

#[test]
fn without_slates_a_long_pause_empties_the_playlist_and_restarts_it_after() {
    // A tile's playlist through an ad nobody can fill: 15 live segments, a short 2 s ad, more
    // live, then a 60 s ad, then live again.
    let start = parse_pdt("2026-12-10T20:00:00.000Z").unwrap();
    let ad = |k: i64| (15..16).contains(&k) || (25..55).contains(&k);
    let seg = |k: i64| (start + k * 2000, format!("https://cdn.example/s{k}.ts"), ad(k));
    let mut tl = Timeline::with_slates(false);
    let mut rendered = Vec::new();
    for edge in 15..70 {
        let first = (edge - 15).max(0);
        tl.update(0, &playlist_of(&(first..edge).map(seg).collect::<Vec<_>>()), &[]);
        rendered.push((edge, tl.render(0, &SLATES)));
    }
    let at = |edge: i64| &rendered.iter().find(|(e, _)| *e == edge).unwrap().1;

    // The short ad is just skipped: the playlist keeps the seconds before it.
    let short = at(20);
    assert!(short.contains("/s14.ts") && short.contains("/s16.ts") && !short.contains("/s15.ts"), "{short}");

    // Early in the long ad the playlist still offers the last live seconds ...
    assert!(at(27).contains("/s24.ts"), "{}", at(27));
    // ... but once nothing came for a while it is empty: a restarted demuxer has nothing to
    // replay. The numbering goes on where the next segment will be.
    let paused = at(40);
    assert!(segment_uris(paused).is_empty(), "{paused}");
    assert_eq!(header(paused, "#EXT-X-MEDIA-SEQUENCE:"), 24, "after 24 live entries (0–14, 16–24)");

    // Live again: the playlist starts with the first segment after the ad, nothing before it.
    let back = at(56);
    assert_eq!(segment_uris(back), vec!["https://cdn.example/s55.ts"], "{back}");
    assert_eq!(header(back, "#EXT-X-MEDIA-SEQUENCE:"), 24);
    let later = at(69);
    assert_eq!(segment_uris(later).first(), Some(&"https://cdn.example/s55.ts"), "{later}");
    assert_eq!(segment_uris(later).len(), 14);
    assert!(!later.contains("#EXT-X-DISCONTINUITY\n"), "the same session: {later}");
}

#[test]
fn simulated_ads_mark_live_segments() {
    let mut pl = parse(EMBED[0]);
    assert!(!pl.has_ads());
    pl.simulate_ads(10, 5);
    assert!(pl.segments.iter().any(|s| s.ad));
    assert!(pl.segments.iter().any(|s| !s.ad));
}
