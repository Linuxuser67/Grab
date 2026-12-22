//! Focused LL-DASH availability-planning regression tests.

use std::time::{Duration, SystemTime};

use super::{
    DashError, DashRepresentationPlan, DashResourceKind, parse_dash_manifest_at,
    plan_dash_representation,
};

const BASE_URL: &str = "https://cdn.example.test/path/manifest.mpd";

#[test]
fn availability_time_offsets_are_finite_and_signed() {
    let elapsed = Duration::from_secs(10);
    let applied = |seconds: f64| {
        super::low_latency::parse_availability_time_offset(seconds)
            .map(|offset| offset.apply(elapsed))
    };
    assert_eq!(applied(30.0), Ok(Duration::from_secs(40)));
    assert_eq!(
        applied(300.001),
        Ok(Duration::from_secs(10) + Duration::from_secs_f64(300.001))
    );
    assert_eq!(
        applied(-1.0),
        Ok(Duration::from_secs(9)),
        "a negative offset makes the Segment available later"
    );
    assert_eq!(
        applied(-30.0),
        Ok(Duration::ZERO),
        "a negative offset beyond the elapsed time saturates"
    );
    let sum = super::low_latency::parse_availability_time_offset(2.0)
        .and_then(|earlier| {
            earlier
                .checked_add(super::low_latency::parse_availability_time_offset(-1.0)?)
                .ok_or(DashError::UnsupportedAddressing)
        })
        .map(|offset| offset.apply(elapsed));
    assert_eq!(
        sum,
        Ok(Duration::from_secs(11)),
        "opposite offsets combine before being applied"
    );
    assert!(applied(f64::INFINITY).is_err());
    assert!(applied(f64::NEG_INFINITY).is_err());
    assert!(applied(f64::NAN).is_err());
    assert!(applied(f64::MAX).is_err());
    assert!(applied(-f64::MAX).is_err());
}

#[test]
fn incomplete_application_mp4_is_a_supported_low_latency_container() {
    super::low_latency::validate_mime(true, Some("application/mp4"))
        .expect("fragmented MP4 subtitles are self-describing ISO BMFF");
    assert!(
        super::low_latency::validate_mime(true, Some("video/mp2t")).is_err(),
        "MPEG-TS stays on fallback"
    );
}

#[test]
fn low_latency_representation_identity_survives_availability_policy_changes() {
    let first_body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="video-init.mp4"
                       media="video-$Number$.m4s"
                       availabilityTimeOffset="1"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let second_body = first_body.replace(
        "availabilityTimeOffset=\"1\"",
        "availabilityTimeOffset=\"4\"",
    );
    let first = parse_dash_manifest_at(
        BASE_URL,
        first_body,
        SystemTime::UNIX_EPOCH + Duration::from_secs(120),
    )
    .expect("initial low-latency MPD should parse");
    let refreshed = parse_dash_manifest_at(
        BASE_URL,
        &second_body,
        SystemTime::UNIX_EPOCH + Duration::from_secs(120),
    )
    .expect("refreshed availability policy should parse");

    let first_representation = &first.video_representations[0];
    let refreshed_representation = &refreshed.video_representations[0];
    assert_eq!(
        first_representation.live_key, refreshed_representation.live_key,
        "availability policy is mutable MPD metadata, not representation identity"
    );
    assert_ne!(
        first_representation.legacy_live_key, refreshed_representation.legacy_live_key,
        "the compatibility key must retain the previous policy-sensitive identity"
    );

    let legacy_plan = plan_dash_representation(
        &first,
        first_representation
            .legacy_live_key
            .as_deref()
            .expect("non-default LL policy has a legacy alias"),
    )
    .expect("an existing queued selection may use the previous live key");
    let refreshed_plan = plan_dash_representation(&refreshed, &refreshed_representation.live_key)
        .expect("the refreshed stable key should plan with the new ATO");
    assert!(legacy_plan.low_latency);
    assert!(refreshed_plan.low_latency);
    assert_ne!(
        legacy_plan.resources, refreshed_plan.resources,
        "a changed ATO changes the current plan without changing the track identity"
    );
}

fn dynamic_mpd(addressing: &str, extra_attributes: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     {extra_attributes}>
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      {addressing}
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#
    )
}

fn dynamic_test_clock(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

#[test]
fn shorter_segment_timeline_on_refresh_does_not_invalidate_availability_offset() {
    let initial_body = dynamic_mpd(
        r#"<SegmentTemplate timescale="1" startNumber="1"
                           initialization="init.mp4" media="seg-$Number$"
                           availabilityTimeOffset="3"
                           availabilityTimeComplete="false">
  <SegmentTimeline><S t="0" d="4" r="-1"/></SegmentTimeline>
</SegmentTemplate>"#,
        r#"timeShiftBufferDepth="PT20S""#,
    );
    let refreshed_body = initial_body.replace("d=\"4\"", "d=\"2\"");
    let initial = parse_dash_manifest_at(BASE_URL, &initial_body, dynamic_test_clock(120))
        .expect("initial segment durations should parse");
    let refreshed = parse_dash_manifest_at(BASE_URL, &refreshed_body, dynamic_test_clock(124))
        .expect("shorter refreshed segment durations should remain supported");

    assert_eq!(
        initial.video_representations[0].live_key, refreshed.video_representations[0].live_key,
        "timeline refreshes and availability-window changes must not alter identity"
    );
    assert!(
        plan_dash_representation(&refreshed, &refreshed.video_representations[0].live_key,).is_ok(),
        "the previously accepted finite offset remains valid with shorter refreshed segments"
    );
}

#[test]
fn dynamic_segment_template_uses_availability_offset_for_chunked_live_segment() {
    let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT1S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="4" startNumber="1"
                       initialization="video-init.mp4"
                       media="video-$Number$.m4s"
                       availabilityTimeOffset="3"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = parse_dash_manifest_at(
        BASE_URL,
        body,
        SystemTime::UNIX_EPOCH + Duration::from_secs(6),
    )
    .expect("supported LL-DASH SegmentTemplate should parse");
    let representation = &manifest.video_representations[0];
    let plan = plan_dash_representation(&manifest, &representation.live_key)
        .expect("LL-DASH representation should expand");

    assert!(plan.low_latency);
    assert_eq!(
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>(),
        vec![1, 2],
        "the current incomplete segment is available at now + ATO"
    );
}

#[test]
fn negative_availability_offset_delays_the_segment_window() {
    let body = dynamic_mpd(
        r#"<SegmentTemplate duration="4" startNumber="1"
                           initialization="init.mp4" media="seg-$Number$"
                           availabilityTimeOffset="-1"
                           availabilityTimeComplete="false"/>"#,
        r#"timeShiftBufferDepth="PT20S""#,
    );
    let numbers = |manifest: &str| {
        let manifest = parse_dash_manifest_at(
            BASE_URL,
            manifest,
            SystemTime::UNIX_EPOCH + Duration::from_secs(8),
        )
        .expect("a finite negative offset should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("incomplete segments are read with a bounded streaming read");
        assert!(plan.low_latency);
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        numbers(&body),
        vec![1],
        "at 8 s a -1 s offset moves the edge back to 7 s, excluding the segment ending at 8 s"
    );
    assert_eq!(
        numbers(&body.replace(
            "availabilityTimeOffset=\"-1\"",
            "availabilityTimeOffset=\"1\""
        )),
        vec![1, 2],
        "the same MPD with a positive offset includes the segment ending at 8 s"
    );
}

#[test]
fn incomplete_segment_without_availability_offset_uses_the_nominal_window() {
    let body = dynamic_mpd(
        r#"<SegmentTemplate duration="4" startNumber="1"
                           initialization="init.mp4" media="seg-$Number$"
                           availabilityTimeComplete="false"/>"#,
        r#"timeShiftBufferDepth="PT20S""#,
    );
    let manifest = parse_dash_manifest_at(
        BASE_URL,
        &body,
        SystemTime::UNIX_EPOCH + Duration::from_secs(6),
    )
    .expect("an incomplete Segment may be advertised without an offset");
    let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
        .expect("the bounded streaming read fetches the incomplete Segment");

    assert!(plan.low_latency);
    assert_eq!(
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>(),
        vec![1],
        "without an offset the availability edge stays at the nominal segment end"
    );
}

#[test]
fn dynamic_segment_template_without_availability_offset_keeps_complete_segment_window() {
    let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT1S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="4" startNumber="1" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = parse_dash_manifest_at(
        BASE_URL,
        body,
        SystemTime::UNIX_EPOCH + Duration::from_secs(6),
    )
    .expect("ordinary dynamic DASH should continue to parse");
    let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
        .expect("ordinary dynamic representation should expand");

    assert!(!plan.low_latency);
    assert_eq!(
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>(),
        vec![1],
        "ordinary dynamic DASH still waits for the nominal segment end"
    );
}

#[test]
fn dynamic_segment_template_inherits_and_bounds_availability_attributes() {
    let inherited = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT1S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="4" startNumber="1"
                       initialization="video-init.mp4"
                       media="video-$Number$.m4s"
                       availabilityTimeOffset="3"/>
      <Representation id="v1" bandwidth="1000">
        <SegmentTemplate availabilityTimeOffset="2"
                         availabilityTimeComplete="false"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest = parse_dash_manifest_at(
        BASE_URL,
        inherited,
        SystemTime::UNIX_EPOCH + Duration::from_secs(5),
    )
    .expect("representation-level values should override inherited template values");
    let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
        .expect("inherited LL-DASH representation should expand");
    assert!(plan.low_latency);
    assert_eq!(
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>(),
        vec![1],
        "the child ATO of two seconds excludes the next segment at t=5; the parent ATO of three seconds would include it"
    );

    let no_offset = inherited.replace(
        "availabilityTimeOffset=\"2\"",
        "availabilityTimeOffset=\"0\"",
    );
    let no_offset_manifest = parse_dash_manifest_at(
        BASE_URL,
        &no_offset,
        SystemTime::UNIX_EPOCH + Duration::from_secs(6),
    )
    .expect("an incomplete segment may be advertised without a positive offset");
    assert!(
        plan_dash_representation(
            &no_offset_manifest,
            &no_offset_manifest.video_representations[0].live_key,
        )
        .expect("the bounded streaming read fetches incomplete segments")
        .low_latency,
        "availabilityTimeComplete=false stays an incomplete Segment"
    );

    let negative_offset = inherited.replace(
        "availabilityTimeOffset=\"2\"",
        "availabilityTimeOffset=\"-1\"",
    );
    assert!(
        parse_dash_manifest_at(
            BASE_URL,
            &negative_offset,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6),
        )
        .is_ok(),
        "a negative offset is bounded and keeps the Segment incomplete"
    );

    let over_segment_offset = inherited.replace(
        "availabilityTimeOffset=\"2\"",
        "availabilityTimeOffset=\"4.1\"",
    );
    assert!(
        parse_dash_manifest_at(
            BASE_URL,
            &over_segment_offset,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6),
        )
        .is_ok(),
        "a segment-duration change must not invalidate a finite, bounded offset"
    );

    let large_offset = inherited.replace(
        "availabilityTimeOffset=\"2\"",
        "availabilityTimeOffset=\"300.001\"",
    );
    assert!(
        parse_dash_manifest_at(
            BASE_URL,
            &large_offset,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6),
        )
        .is_ok(),
        "a large finite offset is accepted when the planner can bound the resource window"
    );

    let non_finite = inherited.replace(
        "availabilityTimeOffset=\"2\"",
        "availabilityTimeOffset=\"INF\"",
    );
    assert!(
        parse_dash_manifest_at(
            BASE_URL,
            &non_finite,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6),
        )
        .is_err(),
        "unbounded availability offsets remain unsupported"
    );

    let missing_init = inherited.replace("initialization=\"video-init.mp4\"\n", "");
    let no_init = parse_dash_manifest_at(
        BASE_URL,
        &missing_init,
        SystemTime::UNIX_EPOCH + Duration::from_secs(6),
    )
    .expect("self-describing fMP4 segments need no initialization resource");
    let plan = plan_dash_representation(&no_init, &no_init.video_representations[0].live_key)
        .expect("a no-init LL-DASH representation should expand");
    assert!(plan.low_latency);
    assert!(
        plan.resources
            .iter()
            .all(|resource| resource.kind == DashResourceKind::Segment),
        "the first media segment carries its own track setup"
    );

    let missing_init_ts = missing_init.replace("mimeType=\"video/mp4\"", "mimeType=\"video/mp2t\"");
    assert_eq!(
        parse_dash_manifest_at(
            BASE_URL,
            &missing_init_ts,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6),
        )
        .err(),
        Some(DashError::UnsupportedAddressing),
        "MPEG-TS without an initialization resource stays on fallback"
    );

    let missing_init_mime = missing_init.replace("mimeType=\"video/mp4\"", "");
    assert_eq!(
        parse_dash_manifest_at(
            BASE_URL,
            &missing_init_mime,
            SystemTime::UNIX_EPOCH + Duration::from_secs(6),
        )
        .err(),
        Some(DashError::UnsupportedAddressing),
        "an undeclared MIME is ambiguous without an initialization resource"
    );
}

/// Two-Period dynamic MPD: `second_period` is the extra `Period` attribute
/// (an explicit `start` or empty for the inferred start), and each
/// `*_policy` is spliced into that Period's `SegmentTemplate`.
fn multi_period_mpd(second_period: &str, first_policy: &str, second_policy: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period id="p1" start="PT0S" duration="PT20S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init1.mp4" media="v1-$Number$.m4s"
                       {first_policy}/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
  <Period id="p2" {second_period} duration="PT20S">
    <AdaptationSet id="10" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init2.mp4" media="v2-$Number$.m4s"
                       {second_policy}/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#
    )
}

const WEBM_LL_BODY: &str = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT4S"
     timeShiftBufferDepth="PT20S">
  <Period start="PT0S">
    <AdaptationSet contentType="video" mimeType="video/webm">
      <SegmentTemplate timescale="1" startNumber="1" duration="4"
                       initialization="init.webm"
                       media="seg-$Number$.webm"
                       availabilityTimeOffset="4"
                       availabilityTimeComplete="false"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

#[test]
fn low_latency_plan_keeps_the_availability_window_across_containers() {
    let manifest = parse_dash_manifest_at(BASE_URL, WEBM_LL_BODY, dynamic_test_clock(120))
        .expect("LL-DASH WebM should parse");
    let representation = &manifest.video_representations[0];
    let plan = plan_dash_representation(&manifest, &representation.live_key)
        .expect("LL-DASH WebM should expand");
    assert!(plan.low_latency);
    assert!(plan.is_webm());
    assert!(
        plan.resources
            .iter()
            .filter(|resource| resource.kind == super::DashResourceKind::Segment)
            .all(|resource| resource.url.path().ends_with(".webm"))
    );

    let mp4_body = WEBM_LL_BODY
        .replace("video/webm", "video/mp4")
        .replace("init.webm", "init.mp4")
        .replace("seg-$Number$.webm", "seg-$Number$.m4s");
    let mp4 = parse_dash_manifest_at(BASE_URL, &mp4_body, dynamic_test_clock(120))
        .expect("the equivalent MP4 LL-DASH should parse");
    let mp4_plan = plan_dash_representation(&mp4, &mp4.video_representations[0].live_key)
        .expect("MP4 LL-DASH should expand");
    let segment_numbers = |plan: &super::DashRepresentationPlan| {
        plan.resources
            .iter()
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        segment_numbers(&plan),
        segment_numbers(&mp4_plan),
        "the container must not change LL availability windowing"
    );
    assert!(!mp4_plan.is_webm());
    assert!(mp4_plan.low_latency);

    let application_body = mp4_body.replace("video/mp4", "application/mp4");
    let application = parse_dash_manifest_at(BASE_URL, &application_body, dynamic_test_clock(120))
        .expect("the ISO BMFF application/mp4 MIME should parse");
    let application_plan =
        plan_dash_representation(&application, &application.video_representations[0].live_key)
            .expect("application/mp4 LL-DASH should expand");
    assert!(!application_plan.is_webm());
    assert!(application_plan.low_latency);
    assert_eq!(
        segment_numbers(&application_plan),
        segment_numbers(&mp4_plan),
        "application/mp4 is the same ISO BMFF container as video/mp4"
    );
}

#[test]
fn low_latency_mime_accepts_mp4_and_webm_only() {
    use super::low_latency::validate_mime;

    assert_eq!(validate_mime(true, Some("video/mp4")), Ok(()));
    assert_eq!(validate_mime(true, Some("audio/mp4")), Ok(()));
    assert_eq!(validate_mime(true, Some("application/mp4")), Ok(()));
    assert_eq!(validate_mime(true, Some("video/webm")), Ok(()));
    assert_eq!(validate_mime(true, Some("audio/webm; codecs=opus")), Ok(()));
    assert_eq!(
        validate_mime(true, Some("video/mp2t")),
        Err(DashError::UnsupportedAddressing)
    );
    assert_eq!(
        validate_mime(true, Some("application/mp2t")),
        Err(DashError::UnsupportedAddressing)
    );
    assert_eq!(
        validate_mime(true, None),
        Err(DashError::UnsupportedAddressing)
    );
    assert_eq!(validate_mime(false, Some("video/mp2t")), Ok(()));
}

#[test]
fn webm_low_latency_fails_closed_on_encryption_or_an_ambiguous_window() {
    let encrypted = WEBM_LL_BODY.replace(
        "<Representation",
        r#"<ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/><Representation"#,
    );
    assert_eq!(
        parse_dash_manifest_at(BASE_URL, &encrypted, dynamic_test_clock(120)).err(),
        Some(DashError::UnsupportedPresentation),
        "encrypted WebM must not enter the live journal"
    );

    let infinite = WEBM_LL_BODY.replace(
        r#"availabilityTimeOffset="4""#,
        r#"availabilityTimeOffset="INF""#,
    );
    assert_eq!(
        parse_dash_manifest_at(BASE_URL, &infinite, dynamic_test_clock(120)).err(),
        Some(DashError::UnsupportedAddressing),
        "INF must be rejected, not captured as an unbounded WebM window"
    );

    // Without an offset the window is the nominal one, read with the bounded
    // streaming transfer, so it is no longer rejected as ambiguous.
    let zero_offset = WEBM_LL_BODY.replace(
        r#"availabilityTimeOffset="4""#,
        r#"availabilityTimeOffset="0""#,
    );
    let manifest = parse_dash_manifest_at(BASE_URL, &zero_offset, dynamic_test_clock(120))
        .expect("a zero offset keeps the nominal WebM window");
    let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
        .expect("the bounded streaming read fetches incomplete WebM segments");
    assert!(plan.low_latency);
    assert!(plan.is_webm());

    let no_init = WEBM_LL_BODY.replace(r#"initialization="init.webm""#, "");
    let manifest = parse_dash_manifest_at(BASE_URL, &no_init, dynamic_test_clock(120))
        .expect("self-describing WebM segments need no initialization resource");
    let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
        .expect("a no-init LL-DASH WebM representation should expand");
    assert!(plan.low_latency);
    assert!(plan.is_webm());
}

/// One explicit SegmentList: `count` contiguous two-second URLs and timeline entries.
fn segment_list_addressing(availability: &str, count: u64) -> String {
    let mut timeline = String::new();
    let mut urls = String::new();
    for index in 0..count {
        let time = index * 2;
        timeline.push_str(&format!(r#"<S t="{time}" d="2"/>"#));
        urls.push_str(&format!(r#"<SegmentURL media="seg-{time}.m4s"/>"#));
    }
    format!(
        r#"<SegmentList timescale="1" {availability}>
  <Initialization sourceURL="init.mp4"/>
  <SegmentTimeline>{timeline}</SegmentTimeline>
  {urls}
</SegmentList>"#
    )
}

#[test]
fn multi_period_low_latency_window_keeps_stable_segment_identity() {
    let body = multi_period_mpd(
        r#"start="PT20S""#,
        r#"availabilityTimeOffset="4" availabilityTimeComplete="false""#,
        r#"availabilityTimeOffset="4" availabilityTimeComplete="false""#,
    );
    let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(30))
        .expect("a multi-Period LL-DASH MPD should parse");
    assert_eq!(manifest.video_representations.len(), 1);
    let representation = &manifest.video_representations[0];
    assert_eq!(
        representation.additional_sources.len(),
        1,
        "the second Period is merged into the same representation"
    );
    let plan = plan_dash_representation(&manifest, &representation.live_key)
        .expect("both LL-DASH Periods should expand");
    assert!(plan.low_latency);
    let initializations = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == DashResourceKind::Initialization)
        .collect::<Vec<_>>();
    assert_eq!(
        initializations.len(),
        2,
        "each Period keeps its own initialization generation"
    );
    assert_eq!(initializations[0].period_start, Duration::ZERO);
    assert_eq!(initializations[1].period_start, Duration::from_secs(20));
    let second_period_segment = plan
        .resources
        .iter()
        .find(|resource| {
            resource.kind == DashResourceKind::Segment
                && resource.period_start == Duration::from_secs(20)
                && resource.segment_number == Some(2)
        })
        .expect("the second Period contributes segment 2");
    assert!(
        second_period_segment
            .filename
            .starts_with("dash-live-segment-p20000-"),
        "later Periods are named by their stable presentation start: {}",
        second_period_segment.filename
    );

    let later = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(34))
        .expect("the next LL-DASH window parses");
    let later_plan = plan_dash_representation(&later, &later.video_representations[0].live_key)
        .expect("the next LL-DASH window expands");
    let staged_name = |plan: &DashRepresentationPlan, period_start: Duration, number: u64| {
        plan.resources
            .iter()
            .find(|resource| {
                resource.kind == DashResourceKind::Segment
                    && resource.period_start == period_start
                    && resource.segment_number == Some(number)
            })
            .map(|resource| resource.filename.clone())
    };
    let second_period_name = staged_name(&plan, Duration::from_secs(20), 2);
    assert!(second_period_name.is_some());
    assert_eq!(
        second_period_name,
        staged_name(&later_plan, Duration::from_secs(20), 2),
        "a retained Period segment keeps its staging filename across a window slide"
    );
    let first_period_name = staged_name(&plan, Duration::ZERO, 5);
    assert!(first_period_name.is_some());
    assert_eq!(
        first_period_name,
        staged_name(&later_plan, Duration::ZERO, 5),
        "the first Period keeps its filename while it remains in the window"
    );
}

#[test]
fn dynamic_segment_list_window_includes_the_incomplete_tail() {
    let complete_body = dynamic_mpd(
        &segment_list_addressing("", 70),
        r#"timeShiftBufferDepth="PT20S""#,
    );
    let chunked_body = dynamic_mpd(
        &segment_list_addressing(
            r#"availabilityTimeOffset="2" availabilityTimeComplete="false""#,
            70,
        ),
        r#"timeShiftBufferDepth="PT20S""#,
    );
    let window = |body: &str| {
        let manifest = parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(120))
            .expect("dynamic SegmentList should parse");
        let representation = &manifest.video_representations[0];
        let plan = plan_dash_representation(&manifest, &representation.live_key)
            .expect("dynamic SegmentList should expand");
        let segment_numbers = plan
            .resources
            .iter()
            .filter(|resource| resource.kind == DashResourceKind::Segment)
            .filter_map(|resource| resource.segment_number)
            .collect::<Vec<_>>();
        (plan.low_latency, segment_numbers)
    };

    let (complete_low_latency, complete) = window(&complete_body);
    assert!(!complete_low_latency);
    assert_eq!(complete.first(), Some(&51));
    assert_eq!(complete.last(), Some(&60));
    assert_eq!(complete.len(), 10);

    let (chunked_low_latency, chunked) = window(&chunked_body);
    assert!(chunked_low_latency);
    assert_eq!(chunked.first(), Some(&51));
    assert_eq!(
        chunked.last(),
        Some(&61),
        "the segment ending after now but within ATO is the incomplete tail"
    );
    assert_eq!(chunked.len(), 11);
}

#[test]
fn dynamic_segment_base_plans_its_single_file_when_available() {
    let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT1S"
     timeShiftBufferDepth="PT20S">
  <Period duration="PT8S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <BaseURL>video.mp4</BaseURL>
        <SegmentBase availabilityTimeOffset="2" availabilityTimeComplete="false"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let early = parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(5))
        .expect("a bounded live SegmentBase should parse");
    let early_plan = plan_dash_representation(&early, &early.video_representations[0].live_key)
        .expect("an unavailable single file waits for the next refresh");
    assert!(early_plan.low_latency);
    assert!(
        !early_plan
            .resources
            .iter()
            .any(|resource| resource.kind == DashResourceKind::Segment),
        "the file ending at 8 s is not available at 5 s with a 2 s offset"
    );

    let ready = parse_dash_manifest_at(BASE_URL, body, dynamic_test_clock(6))
        .expect("the same MPD parses once the file is available");
    let plan = plan_dash_representation(&ready, &ready.video_representations[0].live_key)
        .expect("the single file is planned at its availability start");
    assert!(plan.low_latency);
    let segments = plan
        .resources
        .iter()
        .filter(|resource| resource.kind == DashResourceKind::Segment)
        .collect::<Vec<_>>();
    assert_eq!(segments.len(), 1);
    assert_eq!(
        segments[0].url.as_str(),
        "https://cdn.example.test/path/video.mp4"
    );
    assert_eq!(segments[0].segment_number, Some(0));
    assert_eq!(segments[0].duration, Some(Duration::from_secs(8)));

    let open_ended = body.replace(r#"<Period duration="PT8S">"#, "<Period>");
    let open_manifest = parse_dash_manifest_at(BASE_URL, &open_ended, dynamic_test_clock(6))
        .expect("an open-ended live SegmentBase should parse");
    let open_plan = plan_dash_representation(
        &open_manifest,
        &open_manifest.video_representations[0].live_key,
    )
    .expect("an open-ended single file is planned as it is delivered");
    let open_segment = open_plan
        .resources
        .iter()
        .find(|resource| resource.kind == DashResourceKind::Segment)
        .expect("the single file is the only resource");
    assert_eq!(
        open_segment.duration, None,
        "an unbounded Period has no declared segment end to record"
    );

    let offset_only = body.replace(r#" availabilityTimeComplete="false""#, "");
    let offset_manifest = parse_dash_manifest_at(BASE_URL, &offset_only, dynamic_test_clock(6))
        .expect("an availability offset alone remains supported");
    let offset_plan = plan_dash_representation(
        &offset_manifest,
        &offset_manifest.video_representations[0].live_key,
    )
    .expect("the offset-windowed file expands");
    assert!(
        !offset_plan.low_latency,
        "an offset with complete segments is not chunked low latency"
    );
    assert!(
        offset_plan
            .resources
            .iter()
            .any(|resource| resource.kind == DashResourceKind::Segment)
    );
}

#[test]
fn multi_period_low_latency_uses_the_chunked_policy_of_any_period() {
    let body = multi_period_mpd(
        r#"start="PT20S""#,
        "",
        r#"availabilityTimeOffset="4" availabilityTimeComplete="false""#,
    );
    let manifest = parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(30))
        .expect("a mixed availability multi-Period MPD should parse");
    let plan = plan_dash_representation(&manifest, &manifest.video_representations[0].live_key)
        .expect("the mixed availability window expands");
    assert!(
        plan.low_latency,
        "one chunked Period keeps the whole plan on the low-latency fetch policy"
    );
}

#[test]
fn dynamic_segment_base_rejects_ambiguous_indexed_shapes() {
    let indexed = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"
     type="dynamic"
     availabilityStartTime="1970-01-01T00:00:00Z"
     minimumUpdatePeriod="PT1S">
  <Period duration="PT8S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1" bandwidth="1000">
        <BaseURL>video.mp4</BaseURL>
        <SegmentBase indexRange="0-999"
                     availabilityTimeOffset="2"
                     availabilityTimeComplete="false"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    assert_eq!(
        parse_dash_manifest_at(BASE_URL, indexed, dynamic_test_clock(6)).err(),
        Some(DashError::UnsupportedAddressing),
        "byte ranges from an index carry no availability timing"
    );

    let plain = indexed
        .replace(r#" indexRange="0-999""#, "")
        .replace(r#"availabilityTimeOffset="2""#, "")
        .replace(r#"availabilityTimeComplete="false""#, "");
    assert_eq!(
        parse_dash_manifest_at(BASE_URL, &plain, dynamic_test_clock(6)).err(),
        Some(DashError::UnsupportedAddressing),
        "an ordinary complete live SegmentBase stays on fallback"
    );
}

#[test]
fn multi_period_low_latency_rejects_overlapping_periods_but_allows_a_gap() {
    let overlapping = multi_period_mpd(r#"start="PT10S""#, "", "");
    assert_eq!(
        parse_dash_manifest_at(BASE_URL, &overlapping, dynamic_test_clock(30)).err(),
        Some(DashError::UnsupportedPresentation),
        "a Period starting inside the previous one is rejected"
    );

    let gapped = multi_period_mpd(r#"start="PT25S""#, "", "");
    assert!(
        parse_dash_manifest_at(BASE_URL, &gapped, dynamic_test_clock(30)).is_ok(),
        "a sliding live window may have expired Periods and a gap"
    );
}

#[test]
fn segment_list_incomplete_without_availability_offset_is_supported() {
    let body = dynamic_mpd(
        &segment_list_addressing(r#"availabilityTimeComplete="false""#, 2),
        r#"timeShiftBufferDepth="PT10S""#,
    );
    parse_dash_manifest_at(BASE_URL, &body, dynamic_test_clock(20))
        .expect("an incomplete SegmentList may be advertised without an offset");
}
