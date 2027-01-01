//! Authoritative selection and download planning for native HLS and DASH.

use gettextrs::gettext;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::manifest::{
    HlsAudioRendition, HlsMasterPlan, HlsPlan, HlsSubtitleRendition, HlsVariant,
    dash::{DashError, DashPresentation, DashRepresentationPlan},
};
use crate::manifest_types::{
    ManifestAudioChoice, ManifestChoice, ManifestLookup, ManifestSubtitleChoice,
    ManifestSubtitleMetadata, NativeManifest,
};
use crate::media_types::{
    HlsRenditionHint, HlsSelectionHint, ManifestAudioKey, ManifestContainer, ManifestKind,
    ManifestRepresentationKey, ManifestSource, ManifestSubtitleKey,
};

/// A validated protocol plan ready for the runner to materialize and execute.
#[derive(Debug)]
pub(crate) struct HlsMasterDownloadPlan {
    pub(crate) video_url: Url,
    /// Declared average (else peak) bandwidth of the selected variant, kept
    /// for size estimation.
    pub(crate) video_bandwidth: u64,
    pub(crate) audio_url: Option<Url>,
    pub(crate) subtitle_url: Option<Url>,
    pub(crate) subtitle_language: Option<String>,
    pub(crate) subtitle_metadata: Option<ManifestSubtitleMetadata>,
    pub(crate) inherited_variables: Box<[(String, String)]>,
    pub(crate) independent_segments: bool,
}

#[derive(Debug)]
pub(crate) enum ManifestDownloadPlan {
    HlsMedia(Box<HlsPlan>),
    HlsMaster(Box<HlsMasterDownloadPlan>),
    Dash {
        video: Box<DashRepresentationPlan>,
        audio: Option<Box<DashRepresentationPlan>>,
        subtitle: Option<Box<DashRepresentationPlan>>,
    },
}

/// A failure while re-applying a queued selection to a refreshed manifest.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum ManifestPlanError {
    #[error("The stream manifest is no longer supported")]
    UnsupportedManifestKind,
    #[error("The selected HLS variant is no longer available")]
    HlsVariantUnavailable,
    #[error("The selected HLS audio rendition is no longer available")]
    HlsAudioRenditionUnavailable,
    #[error("The selected HLS subtitle rendition is no longer available")]
    HlsSubtitleRenditionUnavailable,
    #[error("{0}")]
    DashVideo(#[source] DashError),
    #[error("The selected DASH audio representation is no longer available")]
    DashAudioRepresentationUnavailable,
    #[error("{0}")]
    DashAudio(#[source] DashError),
    #[error("The selected DASH subtitle representation is no longer available")]
    DashSubtitleRepresentationUnavailable,
    #[error("{0}")]
    DashSubtitle(#[source] DashError),
    #[error("Native subtitles are not supported for live DASH presentations")]
    UnsupportedLiveDashSubtitles,
    #[error("The selected representation is not valid for this manifest")]
    InvalidRepresentationForManifest,
}

/// Infer a supported output container from a DASH representation MIME type.
pub(crate) fn dash_output_container(mime_type: Option<&str>) -> Option<ManifestContainer> {
    let mime_type = mime_type?.split(';').next()?.trim();
    if mime_type.eq_ignore_ascii_case("video/mp2t")
        || mime_type.eq_ignore_ascii_case("application/mp2t")
    {
        Some(ManifestContainer::Ts)
    } else if mime_type.eq_ignore_ascii_case("video/mp4")
        || mime_type.eq_ignore_ascii_case("application/mp4")
    {
        Some(ManifestContainer::Mp4)
    } else if crate::manifest::dash::is_webm_mime_type(Some(mime_type)) {
        // WebM is a Matroska profile; the Matroska muxer writes both.
        Some(ManifestContainer::Mkv)
    } else {
        None
    }
}

/// Codec classes supported by the app's minimum FFmpeg MP4 muxer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HlsMp4CodecKind {
    Video,
    Audio,
    Subtitle,
}

/// Classify only codec identifiers with a supported MP4 sample entry.
/// Unknown identifiers deliberately retain the conservative Matroska default.
fn hls_mp4_codec_kind(codec: &str) -> Option<HlsMp4CodecKind> {
    let codec = codec.trim();
    if codec.is_empty() {
        return None;
    }

    let (sample_entry, parameters) = codec.split_once('.').unwrap_or((codec, ""));
    let has_parameters = !parameters.is_empty();

    if [
        "avc1", "avc3", "hvc1", "hev1", "dvh1", "av01", "vp09", "vp08", "vvc1", "vvi1",
    ]
    .iter()
    .any(|supported| sample_entry.eq_ignore_ascii_case(supported))
        || (sample_entry.eq_ignore_ascii_case("mp4v") && has_parameters)
    {
        return Some(HlsMp4CodecKind::Video);
    }

    if (sample_entry.eq_ignore_ascii_case("mp4a") && has_parameters)
        || [
            "alac", "flac", "ac-4", "dtsc", "dtsh", "dtsl", "dtse", "mhm1",
        ]
        .iter()
        .any(|supported| sample_entry.eq_ignore_ascii_case(supported))
        || ["ac-3", "ec-3"]
            .iter()
            .any(|supported| codec.eq_ignore_ascii_case(supported))
    {
        return Some(HlsMp4CodecKind::Audio);
    }

    if ["stpp", "wvtt"]
        .iter()
        .any(|supported| sample_entry.eq_ignore_ascii_case(supported))
    {
        return Some(HlsMp4CodecKind::Subtitle);
    }

    None
}

/// Require every advertised codec to be a known MP4 sample-entry family.
/// A referenced separate audio group must declare an audio codec as well.
fn hls_variant_supports_mp4(variant: &HlsVariant) -> bool {
    let Some(codecs) = variant.codecs.as_deref() else {
        return false;
    };

    let mut has_video = false;
    let mut has_audio = false;
    let mut has_subtitle = false;
    for codec in codecs.split(',') {
        match hls_mp4_codec_kind(codec) {
            Some(HlsMp4CodecKind::Video) => has_video = true,
            Some(HlsMp4CodecKind::Audio) => has_audio = true,
            Some(HlsMp4CodecKind::Subtitle) => has_subtitle = true,
            None => return false,
        }
    }

    has_video
        && (variant.audio_group.is_none() || has_audio)
        && (variant.subtitles_group.is_none() || has_subtitle)
}

/// Select the closest representation to the configured video-quality preference.
#[must_use]
pub(crate) fn preferred_choice_index(choices: &[ManifestChoice], quality: &str) -> usize {
    let desired_height = crate::video_quality::quality_height(quality).map(u64::from);
    choices
        .iter()
        .enumerate()
        .min_by_key(|(index, choice)| {
            let height = choice.height.unwrap_or_default();
            let distance = desired_height.map_or(0, |desired| {
                choice
                    .height
                    .map_or(u64::MAX, |height| height.abs_diff(desired))
            });
            (
                distance,
                std::cmp::Reverse(height),
                std::cmp::Reverse(choice.bandwidth.unwrap_or_default()),
                *index,
            )
        })
        .map(|(index, _)| index)
        .unwrap_or(0)
}

impl ManifestLookup {
    /// Build visible choices from highest to lowest quality, retaining manifest order on ties.
    pub(crate) fn choices(&self) -> Vec<ManifestChoice> {
        let mut choices = match &self.manifest {
            NativeManifest::HlsMaster(master) => master
                .variants
                .iter()
                .zip(hls_variant_keys(&master.variants))
                .filter_map(|(variant, key)| {
                    let key = key?;
                    let quality = join_label_parts(
                        resolution_label(variant.width, variant.height),
                        bitrate_label(Some(variant.average_bandwidth.unwrap_or(variant.bandwidth))),
                        codec_label(variant.codecs.as_deref()),
                    );
                    let label = variant
                        .video_rendition_name
                        .as_deref()
                        .map(|name| format!("{} · {quality}", short_label(name)))
                        .unwrap_or(quality);
                    Some(ManifestChoice {
                        key: key.into(),
                        label,
                        height: variant.height,
                        bandwidth: Some(variant.average_bandwidth.unwrap_or(variant.bandwidth)),
                    })
                })
                .collect(),
            NativeManifest::HlsMedia(plan) => {
                // EXT-X-BITRATE declares an approximate peak bitrate in kbps
                // per segment; it labels a choice the probe could not measure
                // (resolution and codec still need the probe).
                let declared_bitrate = plan
                    .declared_bitrate_kbps
                    .and_then(|kbps| kbps.checked_mul(1000));
                vec![ManifestChoice {
                    key: "hls-media".into(),
                    label: match &plan.media_probe {
                        Some(probe) => join_label_parts(
                            resolution_label(
                                Some(u64::from(probe.width)),
                                Some(u64::from(probe.height)),
                            ),
                            bitrate_label(probe.bandwidth_bps),
                            codec_label(probe.codec.as_deref()),
                        ),
                        None => match bitrate_label(declared_bitrate) {
                            Some(bitrate) => {
                                format!("{} · {bitrate}", gettext("Source playlist"))
                            }
                            None => gettext("Source playlist"),
                        },
                    },
                    height: plan
                        .media_probe
                        .as_ref()
                        .map(|probe| u64::from(probe.height)),
                    bandwidth: plan
                        .media_probe
                        .as_ref()
                        .and_then(|probe| probe.bandwidth_bps)
                        .or(declared_bitrate),
                }]
            }
            NativeManifest::Dash(dash) => dash
                .video_representations
                .iter()
                .map(|representation| ManifestChoice {
                    key: representation.key.clone().into(),
                    label: join_label_parts(
                        resolution_label(representation.width, representation.height),
                        bitrate_label(representation.bandwidth),
                        codec_label(representation.codecs.as_deref()),
                    ),
                    height: representation.height,
                    bandwidth: representation.bandwidth,
                })
                .collect(),
        };
        choices.sort_by(|left, right| {
            right
                .height
                .cmp(&left.height)
                .then_with(|| right.bandwidth.cmp(&left.bandwidth))
        });
        choices
    }

    /// List only audio renditions associated with the selected video representation.
    pub(crate) fn audio_choices(
        &self,
        video_key: &ManifestRepresentationKey,
    ) -> Vec<ManifestAudioChoice> {
        match &self.manifest {
            NativeManifest::HlsMaster(master) => {
                let group_id = master
                    .variants
                    .iter()
                    .zip(hls_variant_keys(&master.variants))
                    .find_map(|(variant, key)| {
                        (key.as_deref() == Some(video_key.as_str()))
                            .then_some(variant.audio_group.as_deref())
                            .flatten()
                    });
                let Some(group_id) = group_id else {
                    return Vec::new();
                };
                master
                    .audio_renditions
                    .iter()
                    .zip(hls_audio_rendition_keys(&master.audio_renditions))
                    .filter_map(|(rendition, key)| {
                        let key = key?;
                        (rendition.group_id == group_id).then(|| ManifestAudioChoice {
                            key: key.into(),
                            label: hls_audio_rendition_label(rendition),
                            is_default: rendition.is_default,
                            is_autoselect: rendition.is_autoselect,
                        })
                    })
                    .collect()
            }
            NativeManifest::HlsMedia(_) => Vec::new(),
            NativeManifest::Dash(dash) => {
                if !dash
                    .video_representations
                    .iter()
                    .any(|representation| representation.matches_key(video_key.as_str()))
                {
                    return Vec::new();
                }
                let mut choices = dash
                    .audio_representations
                    .iter()
                    .map(|representation| {
                        let title = representation
                            .language
                            .as_deref()
                            .filter(|language| !language.is_empty())
                            .or(representation.representation_id.as_deref())
                            .map(short_label)
                            .unwrap_or_else(|| gettext("Audio track"));
                        let mut label = join_label_parts(
                            title,
                            bitrate_label(representation.bandwidth),
                            codec_label(representation.codecs.as_deref()),
                        );
                        if representation.is_default_audio {
                            label.push_str(" · ");
                            label.push_str(&gettext("Default"));
                        }
                        ManifestAudioChoice {
                            key: representation.key.clone().into(),
                            label,
                            is_default: representation.is_default_audio,
                            is_autoselect: false,
                        }
                    })
                    .collect::<Vec<_>>();
                choices.sort_by_key(|choice| !choice.is_default);
                choices
            }
        }
    }

    /// List only subtitle renditions associated with the selected video representation.
    pub(crate) fn subtitle_choices(
        &self,
        video_key: &ManifestRepresentationKey,
    ) -> Vec<ManifestSubtitleChoice> {
        match &self.manifest {
            NativeManifest::HlsMaster(master) => {
                let group_id = master
                    .variants
                    .iter()
                    .zip(hls_variant_keys(&master.variants))
                    .find_map(|(variant, key)| {
                        (key.as_deref() == Some(video_key.as_str()))
                            .then_some(variant.subtitles_group.as_deref())
                            .flatten()
                    });
                let Some(group_id) = group_id else {
                    return Vec::new();
                };
                master
                    .subtitle_renditions
                    .iter()
                    .zip(hls_subtitle_rendition_keys(&master.subtitle_renditions))
                    .filter_map(|(rendition, key)| {
                        let key = key?;
                        (rendition.group_id == group_id).then(|| ManifestSubtitleChoice {
                            key: key.into(),
                            language: rendition.language.clone(),
                            is_default: rendition.is_default,
                            is_autoselect: rendition.is_autoselect,
                            is_forced: rendition.is_forced,
                        })
                    })
                    .collect()
            }
            NativeManifest::HlsMedia(_) => Vec::new(),
            NativeManifest::Dash(dash) => {
                if !dash
                    .video_representations
                    .iter()
                    .any(|track| track.matches_key(video_key.as_str()))
                {
                    return Vec::new();
                }
                let mut choices = dash
                    .subtitle_representations
                    .iter()
                    .map(|track| ManifestSubtitleChoice {
                        key: track.key.clone().into(),
                        language: track.language.clone(),
                        is_default: track.is_default_subtitle,
                        is_autoselect: false,
                        is_forced: track.is_forced_subtitle,
                    })
                    .collect::<Vec<_>>();
                choices.sort_by_key(|choice| !choice.is_default);
                choices
            }
        }
    }

    /// Match yt-dlp's preference policy: configured language, then English,
    /// otherwise no subtitles. "off" and an unset preference never select a track.
    #[must_use]
    pub(crate) fn preferred_subtitle_choice_index(
        choices: &[ManifestSubtitleChoice],
        preferred_language: Option<&str>,
    ) -> Option<usize> {
        let preferred = preferred_language?;
        if preferred.eq_ignore_ascii_case("off") {
            return None;
        }
        let preferred_index =
            Self::preferred_subtitle_choice_index_for_language(choices, preferred);
        preferred_index
            .or_else(|| Self::preferred_subtitle_choice_index_for_language(choices, "en"))
    }

    fn preferred_subtitle_choice_index_for_language(
        choices: &[ManifestSubtitleChoice],
        language: &str,
    ) -> Option<usize> {
        choices
            .iter()
            .enumerate()
            .filter(|(_, choice)| {
                choice
                    .language
                    .as_deref()
                    .is_some_and(|available| subtitle_language_matches(language, available))
            })
            .min_by_key(|(index, choice)| {
                (
                    choice.is_forced,
                    !choice.is_default,
                    !choice.is_autoselect,
                    *index,
                )
            })
            .map(|(index, _)| index)
    }

    /// Resolve the selected subtitle key using the same language preference as yt-dlp.
    #[must_use]
    pub(crate) fn preferred_subtitle_key(
        &self,
        video_key: &ManifestRepresentationKey,
        preferred_language: Option<&str>,
    ) -> Option<ManifestSubtitleKey> {
        let choices = self.subtitle_choices(video_key);
        let index = Self::preferred_subtitle_choice_index(&choices, preferred_language)?;
        choices.get(index).map(|choice| choice.key.clone())
    }

    /// Index of the default audio choice, or the first available choice.
    #[must_use]
    pub(crate) fn preferred_audio_choice_index(choices: &[ManifestAudioChoice]) -> usize {
        choices
            .iter()
            .position(|choice| choice.is_default)
            .or_else(|| choices.iter().position(|choice| choice.is_autoselect))
            .unwrap_or(0)
    }

    /// Return the representation closest to the configured video-quality preference.
    pub(crate) fn preferred_source(
        &self,
        quality: &str,
        subtitle_language: Option<&str>,
    ) -> Option<ManifestSource> {
        let choices = self.choices();
        let index = preferred_choice_index(&choices, quality);
        let choice = choices.get(index)?;
        let audio_choices = self.audio_choices(&choice.key);
        let audio_index = Self::preferred_audio_choice_index(&audio_choices);
        let audio_key = audio_choices.get(audio_index).map(|audio| &audio.key);
        let subtitle_key = self.preferred_subtitle_key(&choice.key, subtitle_language);
        self.selected_source(&choice.key, audio_key, subtitle_key.as_ref())
    }

    /// Validate and capture the exact video and optional audio selections.
    pub(crate) fn selected_source(
        &self,
        representation_key: &ManifestRepresentationKey,
        audio_key: Option<&ManifestAudioKey>,
        subtitle_key: Option<&ManifestSubtitleKey>,
    ) -> Option<ManifestSource> {
        let kind =
            match &self.manifest {
                NativeManifest::HlsMaster(master) => {
                    hls_variant_keys(&master.variants)
                        .iter()
                        .any(|key| key.as_deref() == Some(representation_key.as_str()))
                        .then_some(())?;
                    ManifestKind::Hls
                }
                NativeManifest::HlsMedia(_) if representation_key.as_str() == "hls-media" => {
                    ManifestKind::Hls
                }
                NativeManifest::HlsMedia(_) => return None,
                NativeManifest::Dash(dash) => {
                    if !dash.video_representations.iter().any(|representation| {
                        representation.matches_key(representation_key.as_str())
                    }) {
                        return None;
                    }
                    ManifestKind::Dash
                }
            };
        if let Some(selected) = audio_key {
            let valid = match &self.manifest {
                NativeManifest::Dash(dash) => dash
                    .audio_representations
                    .iter()
                    .any(|track| track.matches_key(selected.as_str())),
                NativeManifest::HlsMaster(_) => self
                    .audio_choices(representation_key)
                    .iter()
                    .any(|choice| choice.key == *selected),
                NativeManifest::HlsMedia(_) => false,
            };
            if !valid {
                return None;
            }
        }
        if let Some(selected) = subtitle_key {
            let valid = match &self.manifest {
                NativeManifest::Dash(dash) => dash
                    .subtitle_representations
                    .iter()
                    .any(|track| track.matches_key(selected.as_str())),
                NativeManifest::HlsMaster(_) => self
                    .subtitle_choices(representation_key)
                    .iter()
                    .any(|choice| choice.key == *selected),
                NativeManifest::HlsMedia(_) => false,
            };
            if !valid {
                return None;
            }
        }
        let subtitle_language = subtitle_key
            .and_then(|selected| {
                self.subtitle_choices(representation_key)
                    .into_iter()
                    .find(|choice| choice.key.as_str() == selected.as_str())
            })
            .and_then(|choice| choice.language)
            .as_deref()
            .and_then(normalize_subtitle_language);
        // HLS master previews use the selected variant's CODECS declaration;
        // fetching child playlists again can consume one-shot URLs before download.
        let output_container = match &self.manifest {
            NativeManifest::HlsMaster(master) => master
                .variants
                .iter()
                .zip(hls_variant_keys(&master.variants))
                .find_map(|(variant, key)| {
                    (key.as_deref() == Some(representation_key.as_str())).then_some(variant)
                })
                .filter(|variant| hls_variant_supports_mp4(variant))
                .map(|_| ManifestContainer::Mp4),
            NativeManifest::HlsMedia(plan) => plan.output_container(),
            NativeManifest::Dash(dash) => dash
                .video_representations
                .iter()
                .find(|representation| representation.matches_key(representation_key.as_str()))
                .and_then(|representation| {
                    dash_output_container(representation.mime_type.as_deref())
                }),
        };
        // The master is re-fetched before download and live origins may rotate
        // variant attributes, so persist the attributes that identify this
        // selection without persisting any signed child URL.
        let hls_selection = match &self.manifest {
            NativeManifest::HlsMaster(master) => master
                .variants
                .iter()
                .zip(hls_variant_keys(&master.variants))
                .find_map(|(variant, key)| {
                    (key.as_deref() == Some(representation_key.as_str())).then_some(variant)
                })
                .map(|variant| HlsSelectionHint {
                    width: variant.width,
                    height: variant.height,
                    codecs: variant.codecs.clone(),
                    audio_group: variant.audio_group.clone(),
                    subtitles_group: variant.subtitles_group.clone(),
                    video_rendition_group: variant.video_rendition_group.clone(),
                    video_rendition_name: variant.video_rendition_name.clone(),
                    audio: audio_key
                        .and_then(|key| {
                            hls_audio_rendition_by_key(&master.audio_renditions, key.as_str())
                        })
                        .map(hls_audio_rendition_hint),
                    subtitle: subtitle_key
                        .and_then(|key| {
                            hls_subtitle_rendition_by_key(&master.subtitle_renditions, key.as_str())
                        })
                        .map(hls_subtitle_rendition_hint),
                }),
            NativeManifest::HlsMedia(_) | NativeManifest::Dash(_) => None,
        };
        Some(ManifestSource {
            url: self.source_url.clone(),
            kind,
            authenticated_manifest_hint: false,
            content_type_identified: self.content_type_identified,
            representation_key: representation_key.clone(),
            output_container,
            audio_key: audio_key.cloned(),
            subtitle_key: subtitle_key.cloned(),
            subtitle_language,
            hls_selection,
        })
    }
}

fn hls_audio_rendition_by_key<'a>(
    renditions: &'a [HlsAudioRendition],
    key: &str,
) -> Option<&'a HlsAudioRendition> {
    renditions
        .iter()
        .zip(hls_audio_rendition_keys(renditions))
        .find_map(|(rendition, candidate)| (candidate.as_deref() == Some(key)).then_some(rendition))
}

fn hls_subtitle_rendition_by_key<'a>(
    renditions: &'a [HlsSubtitleRendition],
    key: &str,
) -> Option<&'a HlsSubtitleRendition> {
    renditions
        .iter()
        .zip(hls_subtitle_rendition_keys(renditions))
        .find_map(|(rendition, candidate)| (candidate.as_deref() == Some(key)).then_some(rendition))
}

fn hls_audio_rendition_hint(rendition: &HlsAudioRendition) -> HlsRenditionHint {
    HlsRenditionHint {
        group_id: rendition.group_id.clone(),
        name: rendition.name.clone(),
        language: rendition.language.clone(),
    }
}

fn hls_subtitle_rendition_hint(rendition: &HlsSubtitleRendition) -> HlsRenditionHint {
    HlsRenditionHint {
        group_id: rendition.group_id.clone(),
        name: rendition.name.clone(),
        language: rendition.language.clone(),
    }
}

/// Canonical video codec family without profile/level suffixes: live ladders
/// may adjust their `CODECS` strings between fetches without changing family.
fn hls_video_codec_family(codecs: Option<&str>) -> Option<&'static str> {
    codecs?.split(',').find_map(|codec| {
        let sample_entry = codec.trim().split('.').next().unwrap_or_default();
        if ["avc1", "avc3"]
            .iter()
            .any(|family| sample_entry.eq_ignore_ascii_case(family))
        {
            Some("h264")
        } else if ["hvc1", "hev1", "dvh1"]
            .iter()
            .any(|family| sample_entry.eq_ignore_ascii_case(family))
        {
            Some("hevc")
        } else if sample_entry.eq_ignore_ascii_case("av01") {
            Some("av1")
        } else if sample_entry.eq_ignore_ascii_case("vp09") {
            Some("vp9")
        } else if sample_entry.eq_ignore_ascii_case("vp8") {
            Some("vp8")
        } else if sample_entry.eq_ignore_ascii_case("mp4v") {
            Some("mpeg4")
        } else {
            None
        }
    })
}

fn hls_codec_families_match(variant: Option<&str>, hint: Option<&str>) -> bool {
    match hls_video_codec_family(hint) {
        // A requested video family must be declared by the variant: an
        // audio-only or codec-less variant is not the previewed video.
        Some(family) => hls_video_codec_family(variant) == Some(family),
        None => true,
    }
}

fn hls_resolution_matches(variant: &HlsVariant, hint: &HlsSelectionHint) -> bool {
    // A declared hint dimension must be declared identically by the variant;
    // a missing RESOLUTION is never an identity match.
    hint.width.is_none_or(|width| variant.width == Some(width))
        && hint
            .height
            .is_none_or(|height| variant.height == Some(height))
}

fn hls_variant_groups_match(variant: &HlsVariant, hint: &HlsSelectionHint) -> bool {
    variant.audio_group == hint.audio_group
        && variant.subtitles_group == hint.subtitles_group
        && variant.video_rendition_group == hint.video_rendition_group
        && (hint.video_rendition_name.is_none()
            || variant.video_rendition_name == hint.video_rendition_name)
}

fn hls_variant_identity_matches(variant: &HlsVariant, hint: &HlsSelectionHint) -> bool {
    hls_resolution_matches(variant, hint)
        && hls_codec_families_match(variant.codecs.as_deref(), hint.codecs.as_deref())
        && hls_variant_groups_match(variant, hint)
}

/// Closest variant at or below the previewed height, preferring the previewed
/// codec family, then the higher bandwidth, then manifest order.
fn hls_closest_variant<'a>(
    variants: &'a [HlsVariant],
    hint: &HlsSelectionHint,
) -> Option<&'a HlsVariant> {
    let height = hint.height?;
    let family = hls_video_codec_family(hint.codecs.as_deref());
    variants
        .iter()
        .enumerate()
        .filter_map(|(index, variant)| {
            let variant_height = variant.height?;
            (variant_height <= height).then_some((index, variant))
        })
        .min_by_key(|(index, variant)| {
            (
                std::cmp::Reverse(variant.height.unwrap_or_default()),
                u8::from(hls_video_codec_family(variant.codecs.as_deref()) != family),
                std::cmp::Reverse(variant.bandwidth),
                *index,
            )
        })
        .map(|(_, variant)| variant)
}

/// Re-select the previewed variant after the master playlist changed: exact
/// key first, then resolution + codec family + rendition groups, then the
/// closest variant at or below the previewed height.
fn reselect_hls_variant<'a>(
    master: &'a HlsMasterPlan,
    source: &ManifestSource,
) -> Option<&'a HlsVariant> {
    let exact = master
        .variants
        .iter()
        .zip(hls_variant_keys(&master.variants))
        .find_map(|(variant, key)| {
            (key.as_deref() == Some(source.representation_key.as_str())).then_some(variant)
        });
    exact.or_else(|| {
        let hint = source.hls_selection.as_ref()?;
        master
            .variants
            .iter()
            .enumerate()
            .filter(|(_, variant)| hls_variant_identity_matches(variant, hint))
            .min_by_key(|(index, variant)| (std::cmp::Reverse(variant.bandwidth), *index))
            .map(|(_, variant)| variant)
            .or_else(|| hls_closest_variant(&master.variants, hint))
    })
}

fn hls_languages_match(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => subtitle_language_matches(right, left),
        _ => true,
    }
}

fn hls_rendition_identity_matches(
    group_id: &str,
    name: &str,
    language: Option<&str>,
    hint: &HlsRenditionHint,
) -> bool {
    group_id == hint.group_id
        && name == hint.name
        && hls_languages_match(language, hint.language.as_deref())
}

/// Resolve the selected audio rendition, re-identifying it by group, name and
/// language when its key changed. A rendition from another audio group is a
/// mismatch, never a silent substitution.
fn resolve_hls_audio_rendition<'a>(
    renditions: &'a [HlsAudioRendition],
    variant: &HlsVariant,
    selected_key: &str,
    hint: Option<&HlsRenditionHint>,
) -> Result<&'a HlsAudioRendition, ManifestPlanError> {
    let selected = hls_audio_rendition_by_key(renditions, selected_key)
        .or_else(|| {
            hint.and_then(|hint| {
                renditions.iter().find(|rendition| {
                    hls_rendition_identity_matches(
                        &rendition.group_id,
                        &rendition.name,
                        rendition.language.as_deref(),
                        hint,
                    )
                })
            })
        })
        .ok_or(ManifestPlanError::HlsAudioRenditionUnavailable)?;
    if variant.audio_group.as_deref() != Some(selected.group_id.as_str()) {
        return Err(ManifestPlanError::HlsAudioRenditionUnavailable);
    }
    Ok(selected)
}

/// Subtitle counterpart of [`resolve_hls_audio_rendition`].
fn resolve_hls_subtitle_rendition<'a>(
    renditions: &'a [HlsSubtitleRendition],
    variant: &HlsVariant,
    selected_key: &str,
    hint: Option<&HlsRenditionHint>,
) -> Result<&'a HlsSubtitleRendition, ManifestPlanError> {
    let selected = hls_subtitle_rendition_by_key(renditions, selected_key)
        .or_else(|| {
            hint.and_then(|hint| {
                renditions.iter().find(|rendition| {
                    hls_rendition_identity_matches(
                        &rendition.group_id,
                        &rendition.name,
                        rendition.language.as_deref(),
                        hint,
                    )
                })
            })
        })
        .ok_or(ManifestPlanError::HlsSubtitleRenditionUnavailable)?;
    if variant.subtitles_group.as_deref() != Some(selected.group_id.as_str()) {
        return Err(ManifestPlanError::HlsSubtitleRenditionUnavailable);
    }
    Ok(selected)
}

/// Apply the persisted selection to the freshly parsed manifest exactly once.
///
/// The returned plan contains the selected representation and all DASH
/// resources, or the HLS child-playlist URLs that the runner fetches before
/// executing the media playlists.
///
/// # Errors
/// Returns a typed selection error when the manifest kind, representation, or
/// selected rendition is no longer available. DASH planning errors retain the
/// underlying `DashError` as their source.
pub(crate) fn download_plan(
    lookup: ManifestLookup,
    source: &ManifestSource,
) -> Result<ManifestDownloadPlan, ManifestPlanError> {
    if lookup.kind() != source.kind {
        return Err(ManifestPlanError::UnsupportedManifestKind);
    }

    match (lookup.manifest, source.kind) {
        (NativeManifest::HlsMedia(plan), ManifestKind::Hls)
            if source.representation_key.as_str() == "hls-media" =>
        {
            Ok(ManifestDownloadPlan::HlsMedia(plan))
        }
        (NativeManifest::HlsMaster(master), ManifestKind::Hls) => {
            let variant = reselect_hls_variant(&master, source)
                .ok_or(ManifestPlanError::HlsVariantUnavailable)?;
            let selection = source.hls_selection.as_ref();
            let selected_audio = match source.audio_key.as_deref() {
                Some(audio_key) => Some(resolve_hls_audio_rendition(
                    &master.audio_renditions,
                    variant,
                    audio_key,
                    selection.and_then(|hint| hint.audio.as_ref()),
                )?),
                None => variant.audio_group.as_deref().and_then(|group| {
                    master
                        .audio_renditions
                        .iter()
                        .filter(|rendition| rendition.group_id == group)
                        .find(|rendition| rendition.is_default)
                        .or_else(|| {
                            master
                                .audio_renditions
                                .iter()
                                .filter(|rendition| rendition.group_id == group)
                                .find(|rendition| rendition.is_autoselect)
                        })
                        .or_else(|| {
                            master
                                .audio_renditions
                                .iter()
                                .find(|rendition| rendition.group_id == group)
                        })
                }),
            };
            let selected_subtitle = source
                .subtitle_key
                .as_deref()
                .map(|subtitle_key| {
                    resolve_hls_subtitle_rendition(
                        &master.subtitle_renditions,
                        variant,
                        subtitle_key,
                        selection.and_then(|hint| hint.subtitle.as_ref()),
                    )
                })
                .transpose()?;
            let subtitle_metadata = selected_subtitle.map(|rendition| ManifestSubtitleMetadata {
                language: rendition.language.clone(),
                name: Some(rendition.name.clone()),
                is_default: rendition.is_default,
                is_forced: rendition.is_forced,
            });
            Ok(ManifestDownloadPlan::HlsMaster(Box::new(
                HlsMasterDownloadPlan {
                    video_url: variant.url.clone(),
                    video_bandwidth: variant.average_bandwidth.unwrap_or(variant.bandwidth),
                    audio_url: selected_audio.and_then(|rendition| rendition.url.clone()),
                    subtitle_url: selected_subtitle.map(|rendition| rendition.url.clone()),
                    subtitle_language: selected_subtitle
                        .and_then(|rendition| rendition.language.clone()),
                    subtitle_metadata,
                    inherited_variables: master.inherited_variables.clone(),
                    independent_segments: master.independent_segments,
                },
            )))
        }
        (NativeManifest::Dash(dash), ManifestKind::Dash) => {
            if !dash.chapters.is_empty() {
                // Ad metadata never changes the download, but a marker is
                // worth seeing in debug logs.
                tracing::debug!(
                    chapters = dash.chapters.len(),
                    "DASH chapter markers on the source"
                );
            }
            let video = crate::manifest::dash::plan_dash_representation(
                &dash,
                source.representation_key.as_str(),
            )
            .map_err(ManifestPlanError::DashVideo)?;
            let selected_audio = match source.audio_key.as_deref() {
                Some(audio_key) => Some(
                    dash.audio_representations
                        .iter()
                        .find(|track| track.matches_key(audio_key))
                        .ok_or(ManifestPlanError::DashAudioRepresentationUnavailable)?,
                ),
                None => dash.default_audio(),
            };
            let audio = selected_audio
                .map(|track| {
                    let plan_key = if source.representation_key.as_str().starts_with("dash-live-")
                        || source.audio_key.as_deref() == Some(track.live_key.as_str())
                    {
                        track.live_key.as_str()
                    } else {
                        track.key.as_str()
                    };
                    crate::manifest::dash::plan_dash_representation(&dash, plan_key)
                        .map(Box::new)
                        .map_err(ManifestPlanError::DashAudio)
                })
                .transpose()?;
            let subtitle = match source.subtitle_key.as_deref() {
                Some(_) if matches!(&dash.presentation, DashPresentation::Dynamic(_)) => {
                    return Err(ManifestPlanError::UnsupportedLiveDashSubtitles);
                }
                Some(key) => {
                    let track = dash
                        .subtitle_representations
                        .iter()
                        .find(|track| track.matches_key(key))
                        .ok_or(ManifestPlanError::DashSubtitleRepresentationUnavailable)?;
                    Some(Box::new(
                        crate::manifest::dash::plan_dash_representation(&dash, &track.key)
                            .map_err(ManifestPlanError::DashSubtitle)?,
                    ))
                }
                None => None,
            };
            Ok(ManifestDownloadPlan::Dash {
                video: Box::new(video),
                audio,
                subtitle,
            })
        }
        _ => Err(ManifestPlanError::InvalidRepresentationForManifest),
    }
}

#[must_use]
fn stable_hls_track_key(prefix: &str, track_kind: &[u8], stable_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"grab-hls-stable-track\0");
    hasher.update(track_kind);
    hasher.update([0]);
    hasher.update(stable_id.as_bytes());
    let digest = hasher.finalize();
    let fingerprint: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{prefix}{fingerprint}")
}

/// Content-derived identity for HLS tracks whose origin provides no Apple
/// stable IDs. The hash deliberately ignores the child host, port, and query
/// string so the identity survives CDN and signed-URL rotation. It does not
/// survive path-embedded session tokens: those rows degrade to the documented
/// "no longer available" fallback instead of picking a wrong track. Truly
/// identical tracks collide into one key and fail intake validation instead
/// of being silently disambiguated. Costs one in-memory SHA-256 per track:
/// no extra network traffic.
#[must_use]
fn derived_hls_track_key(prefix: &str, track_kind: &[u8], fields: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"grab-hls-content-track\0");
    hasher.update(track_kind);
    hasher.update([0]);
    for field in fields {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field);
    }
    let digest = hasher.finalize();
    let fingerprint: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{prefix}{fingerprint}")
}

/// Variant content identity: child path plus the quality ladder. Bandwidth is
/// deliberately excluded — advertised `BANDWIDTH`/`AVERAGE-BANDWIDTH` values
/// can differ between fetches, and ladder steps almost always differ in path,
/// resolution, codecs, or frame rate. Rendition content identities drop
/// language for the same reason (`en-US` vs `en` rotates between fetches; the
/// group, name, and default flag separate language variants).
///
/// Like every content key, always `Some`: `None` arms on consumers are dead
/// but kept for the same `Option` plumbing as Apple IDs.
#[must_use]
fn hls_variant_content_key(variant: &HlsVariant) -> String {
    if let Some(group_id) = variant.video_rendition_group.as_deref() {
        let variant_identity = variant
            .stable_variant_id
            .as_deref()
            .or(variant.video_variant_path.as_deref())
            .unwrap_or_else(|| variant.url.path());
        let rendition_identity = variant
            .stable_video_rendition_id
            .as_deref()
            .or(variant.video_rendition_name.as_deref())
            .unwrap_or_default();
        let rendition_path = if variant.stable_video_rendition_id.is_some() {
            &b""[..]
        } else {
            variant.url.path().as_bytes()
        };
        return derived_hls_track_key(
            "hls-variant-",
            b"variant-video-rendition",
            &[
                variant_identity.as_bytes(),
                group_id.as_bytes(),
                rendition_identity.as_bytes(),
                rendition_path,
                &variant.width.unwrap_or_default().to_le_bytes(),
                &variant.height.unwrap_or_default().to_le_bytes(),
                &variant
                    .frame_rate
                    .unwrap_or_default()
                    .to_bits()
                    .to_le_bytes(),
                variant.codecs.as_deref().unwrap_or_default().as_bytes(),
                variant
                    .video_range
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes(),
                variant
                    .audio_group
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes(),
                variant
                    .subtitles_group
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes(),
            ],
        );
    }
    derived_hls_track_key(
        "hls-variant-",
        b"variant",
        &[
            variant.url.path().as_bytes(),
            &variant.width.unwrap_or_default().to_le_bytes(),
            &variant.height.unwrap_or_default().to_le_bytes(),
            &variant
                .frame_rate
                .unwrap_or_default()
                .to_bits()
                .to_le_bytes(),
            variant.codecs.as_deref().unwrap_or_default().as_bytes(),
            variant
                .video_range
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            variant
                .audio_group
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            variant
                .subtitles_group
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        ],
    )
}

/// Audio rendition content identity: group, label, default flag, and child
/// path. Deliberately omits language: origins may emit `en-US` or `en`
/// between fetches, so language variants are separated by group, name, and
/// default flag. Always `Some` (see `hls_variant_content_key`).
#[must_use]
fn hls_audio_rendition_content_key(rendition: &HlsAudioRendition) -> String {
    derived_hls_track_key(
        "hls-audio-",
        b"rendition",
        &[
            rendition.group_id.as_bytes(),
            rendition.name.as_bytes(),
            &[
                u8::from(rendition.is_default),
                u8::from(rendition.is_autoselect),
            ],
            rendition
                .assoc_language
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            rendition
                .characteristics
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            rendition.channels.as_deref().unwrap_or_default().as_bytes(),
            rendition
                .url
                .as_ref()
                .map_or(&b"<embedded>"[..], |url| url.path().as_bytes()),
        ],
    )
}

/// Subtitle rendition content identity: group, label, default flag, and
/// child path; language omitted as in `hls_audio_rendition_content_key`.
/// Always `Some` (see `hls_variant_content_key`).
#[must_use]
fn hls_subtitle_rendition_content_key(rendition: &HlsSubtitleRendition) -> String {
    derived_hls_track_key(
        "hls-subtitle-",
        b"subtitle",
        &[
            rendition.group_id.as_bytes(),
            rendition.name.as_bytes(),
            &[
                u8::from(rendition.is_default),
                u8::from(rendition.is_autoselect),
                u8::from(rendition.is_forced),
            ],
            rendition
                .assoc_language
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            rendition
                .characteristics
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
            rendition.url.path().as_bytes(),
        ],
    )
}

#[must_use]
pub(crate) fn hls_audio_rendition_key(rendition: &HlsAudioRendition) -> Option<String> {
    Some(
        rendition
            .stable_rendition_id
            .as_deref()
            .map(|stable_id| stable_hls_track_key("hls-audio-", b"rendition", stable_id))
            .unwrap_or_else(|| hls_audio_rendition_content_key(rendition)),
    )
}

/// Build keys for subtitle renditions: Apple stable rendition IDs, else a
/// derived content identity.
#[must_use]
pub(crate) fn hls_subtitle_rendition_key(rendition: &HlsSubtitleRendition) -> Option<String> {
    Some(
        rendition
            .stable_rendition_id
            .as_deref()
            .map(|stable_id| stable_hls_track_key("hls-subtitle-", b"subtitle", stable_id))
            .unwrap_or_else(|| hls_subtitle_rendition_content_key(rendition)),
    )
}

#[must_use]
pub(crate) fn hls_subtitle_rendition_keys(
    renditions: &[HlsSubtitleRendition],
) -> Vec<Option<String>> {
    renditions.iter().map(hls_subtitle_rendition_key).collect()
}

fn normalize_subtitle_language(language: &str) -> Option<String> {
    let primary = language
        .split(['-', '_'])
        .next()
        .unwrap_or(language)
        .to_ascii_lowercase();
    let normalized = match primary.as_str() {
        "eng" => "en",
        "ara" => "ar",
        "deu" | "ger" => "de",
        "spa" => "es",
        "fra" | "fre" => "fr",
        "hin" => "hi",
        "ind" => "id",
        "ita" => "it",
        "jpn" => "ja",
        "kor" => "ko",
        "nld" | "dut" => "nl",
        "pol" => "pl",
        "por" => "pt",
        "rus" => "ru",
        "tur" => "tr",
        "vie" => "vi",
        "zho" | "chi" => "zh",
        code => code,
    };
    crate::video_prefs::subtitle_lang_active(normalized)
}

pub(crate) fn subtitle_language_matches(preferred: &str, available: &str) -> bool {
    let preferred = preferred
        .split(['-', '_'])
        .next()
        .unwrap_or(preferred)
        .to_ascii_lowercase();
    let available = available
        .split(['-', '_'])
        .next()
        .unwrap_or(available)
        .to_ascii_lowercase();
    if preferred == available {
        return true;
    }
    const ALIASES: &[(&str, &str)] = &[
        ("en", "eng"),
        ("ar", "ara"),
        ("de", "deu"),
        ("de", "ger"),
        ("es", "spa"),
        ("fr", "fra"),
        ("fr", "fre"),
        ("hi", "hin"),
        ("id", "ind"),
        ("it", "ita"),
        ("ja", "jpn"),
        ("ko", "kor"),
        ("nl", "nld"),
        ("nl", "dut"),
        ("pl", "pol"),
        ("pt", "por"),
        ("ru", "rus"),
        ("tr", "tur"),
        ("vi", "vie"),
        ("zh", "zho"),
        ("zh", "chi"),
    ];
    ALIASES.iter().any(|(two, three)| {
        (preferred == *two && available == *three) || (preferred == *three && available == *two)
    })
}

/// Build keys for renditions: Apple stable rendition IDs, else derived content identities.
#[must_use]
pub(crate) fn hls_audio_rendition_keys(renditions: &[HlsAudioRendition]) -> Vec<Option<String>> {
    renditions.iter().map(hls_audio_rendition_key).collect()
}

fn hls_audio_rendition_label(rendition: &HlsAudioRendition) -> String {
    let language = rendition
        .language
        .as_deref()
        .filter(|language| !language.is_empty());
    let name = (!rendition.name.is_empty()).then_some(rendition.name.as_str());
    let mut parts = Vec::with_capacity(3);
    if let Some(language) = language {
        parts.push(short_label(language));
    }
    if let Some(name) = name.filter(|name| Some(*name) != language) {
        parts.push(short_label(name));
    }
    if let Some(assoc_language) = rendition
        .assoc_language
        .as_deref()
        .filter(|language| !language.is_empty())
    {
        parts.push(format!(
            "{}: {}",
            gettext("Associated language"),
            short_label(assoc_language)
        ));
    }
    if let Some(channels) = rendition
        .channels
        .as_deref()
        .filter(|channels| !channels.is_empty())
    {
        parts.push(format!(
            "{}: {}",
            gettext("Channels"),
            short_label(channels)
        ));
    }
    if rendition.characteristics.as_deref().is_some_and(|value| {
        value
            .split(',')
            .any(|item| item.trim() == "public.accessibility.describes-video")
    }) {
        parts.push(gettext("Audio description"));
    }
    if rendition.url.is_none() {
        parts.push(gettext("Embedded audio"));
    }
    if rendition.is_default {
        parts.push(gettext("Default"));
    } else if rendition.is_autoselect {
        parts.push(gettext("Auto-selectable"));
    }
    if parts.is_empty() {
        gettext("Audio track")
    } else {
        parts.join(" · ")
    }
}

#[must_use]
pub(crate) fn hls_variant_key(variant: &HlsVariant) -> Option<String> {
    if variant.video_rendition_group.is_some() {
        if let (Some(variant_id), Some(rendition_id)) = (
            variant.stable_variant_id.as_deref(),
            variant.stable_video_rendition_id.as_deref(),
        ) {
            return Some(derived_hls_track_key(
                "hls-variant-",
                b"variant-video-rendition",
                &[variant_id.as_bytes(), rendition_id.as_bytes()],
            ));
        }
        return Some(hls_variant_content_key(variant));
    }
    Some(
        variant
            .stable_variant_id
            .as_deref()
            .map(|stable_id| stable_hls_track_key("hls-variant-", b"variant", stable_id))
            .unwrap_or_else(|| hls_variant_content_key(variant)),
    )
}

/// Build keys for variants: Apple stable variant IDs, else derived content identities.
#[must_use]
pub(crate) fn hls_variant_keys(variants: &[HlsVariant]) -> Vec<Option<String>> {
    variants.iter().map(hls_variant_key).collect()
}

fn resolution_label(width: Option<u64>, height: Option<u64>) -> String {
    match (width, height) {
        (_, Some(height)) if height > 0 => format!("{height}p"),
        (Some(width), _) if width > 0 => format!("{width}px wide"),
        _ => gettext("Unknown resolution"),
    }
}

fn bitrate_label(bandwidth: Option<u64>) -> Option<String> {
    bandwidth
        .filter(|bandwidth| *bandwidth > 0)
        .map(|bandwidth| format!("{:.1} Mb/s", bandwidth as f64 / 1_000_000.0))
}

fn codec_label(codecs: Option<&str>) -> Option<String> {
    codecs.filter(|codecs| !codecs.is_empty()).map(short_label)
}

fn short_label(value: &str) -> String {
    const MAX_LABEL_CHARS: usize = 36;
    static FORMAT_CHARACTERS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let format_characters = FORMAT_CHARACTERS.get_or_init(|| {
        regex::Regex::new(r"\p{Cf}").expect("Unicode format-character regex is valid")
    });
    // Server-controlled names reach picker labels: strip control and
    // Unicode format characters (bidi overrides can visually reorder the
    // appended quality text), mirroring sanitize_display_name.
    let mut label = String::new();
    let mut kept = 0usize;
    let mut buffer = [0; 4];
    for character in value.chars() {
        if character.is_control() || format_characters.is_match(character.encode_utf8(&mut buffer))
        {
            continue;
        }
        kept += 1;
        if kept <= MAX_LABEL_CHARS {
            label.push(character);
        }
    }
    if kept > MAX_LABEL_CHARS {
        label.push('…');
    }
    label
}

fn join_label_parts(resolution: String, bitrate: Option<String>, codecs: Option<String>) -> String {
    let mut parts = vec![resolution];
    parts.extend(bitrate);
    parts.extend(codecs);
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_label_strips_bidi_and_control_characters() {
        assert_eq!(short_label("a\u{202e}b\u{200e}c"), "abc");
        assert_eq!(short_label("x\u{0007}y"), "xy");
        assert_eq!(short_label("plain label"), "plain label");
    }

    #[test]
    fn subtitle_preference_uses_english_fallback_but_not_manifest_default() {
        let choices = vec![
            ManifestSubtitleChoice {
                key: "fr".into(),
                language: Some("fr".to_string()),
                is_default: true,
                is_autoselect: true,
                is_forced: false,
            },
            ManifestSubtitleChoice {
                key: "en".into(),
                language: Some("en".to_string()),
                is_default: false,
                is_autoselect: false,
                is_forced: false,
            },
        ];

        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, Some("de")),
            Some(1),
            "native selection follows yt-dlp: requested language, then English"
        );
        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, Some("off")),
            None
        );
        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, None),
            None
        );
    }

    #[test]
    fn subtitle_selection_prefers_regular_tracks_then_default_and_autoselect() {
        let choices = vec![
            ManifestSubtitleChoice {
                key: "forced".into(),
                language: Some("en".to_string()),
                is_default: true,
                is_autoselect: true,
                is_forced: true,
            },
            ManifestSubtitleChoice {
                key: "regular-auto".into(),
                language: Some("en".to_string()),
                is_default: false,
                is_autoselect: true,
                is_forced: false,
            },
            ManifestSubtitleChoice {
                key: "regular-default".into(),
                language: Some("en".to_string()),
                is_default: true,
                is_autoselect: true,
                is_forced: false,
            },
        ];
        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, Some("en")),
            Some(2),
            "the regular rendition is preferred over a forced-only rendition"
        );
    }

    #[test]
    fn audio_selection_prefers_default_then_autoselect_then_first() {
        let choices = vec![
            ManifestAudioChoice {
                key: "first".into(),
                label: "First".to_string(),
                is_default: false,
                is_autoselect: false,
            },
            ManifestAudioChoice {
                key: "auto".into(),
                label: "Auto".to_string(),
                is_default: false,
                is_autoselect: true,
            },
        ];
        assert_eq!(ManifestLookup::preferred_audio_choice_index(&choices), 1);
        let mut default_choices = choices.clone();
        default_choices[0].is_default = true;
        assert_eq!(
            ManifestLookup::preferred_audio_choice_index(&default_choices),
            0
        );
    }

    fn selected_hls_master_output_container(
        body: &[u8],
        variant_index: usize,
    ) -> Option<ManifestContainer> {
        let source_url = "https://cdn.example.test/master.m3u8";
        let master = crate::manifest::parse_hls_master_playlist(source_url, body)
            .expect("valid HLS master playlist");
        let variant_keys = hls_variant_keys(&master.variants);
        let video_key = ManifestRepresentationKey::from(
            variant_keys
                .get(variant_index)
                .and_then(Option::as_deref)
                .expect("stable HLS video key"),
        );
        let lookup = ManifestLookup {
            source_url: source_url.to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };

        lookup
            .selected_source(&video_key, None, None)
            .expect("selected HLS variant")
            .output_container
    }

    #[test]
    fn hls_master_selects_mp4_for_known_compatible_video_and_audio_codecs() {
        let body = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO="audio",CODECS="avc1.640028,mp4a.40.2"
video/1080p.m3u8
"##;

        assert_eq!(
            selected_hls_master_output_container(body, 0),
            Some(ManifestContainer::Mp4)
        );
    }

    #[test]
    fn hls_master_selects_mp4_for_a_compatible_video_only_variant() {
        let body = br##"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS="hvc1.1.6.L93.B0"
video/1080p.m3u8
"##;

        assert_eq!(
            selected_hls_master_output_container(body, 0),
            Some(ManifestContainer::Mp4)
        );
    }

    #[test]
    fn hls_master_requires_supported_codec_metadata_for_referenced_subtitle_groups() {
        let compatible = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,SUBTITLES="subs",CODECS="avc1.640028,stpp.ttml.im1t"
video/1080p.m3u8
"##;
        let missing = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,SUBTITLES="subs",CODECS="avc1.640028"
video/1080p.m3u8
"##;
        let unsupported = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,SUBTITLES="subs",CODECS="avc1.640028,foo.bar"
video/1080p.m3u8
"##;

        assert_eq!(
            selected_hls_master_output_container(compatible, 0),
            Some(ManifestContainer::Mp4)
        );
        assert_eq!(selected_hls_master_output_container(missing, 0), None);
        assert_eq!(selected_hls_master_output_container(unsupported, 0), None);
    }

    #[test]
    fn hls_master_uses_the_selected_variant_codec_metadata() {
        let body = br##"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS="vp8"
video/low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS="avc1.640028"
video/high.m3u8
"##;

        assert_eq!(selected_hls_master_output_container(body, 0), None);
        assert_eq!(
            selected_hls_master_output_container(body, 1),
            Some(ManifestContainer::Mp4)
        );
    }

    #[test]
    fn hls_master_keeps_mkv_default_when_codec_metadata_is_missing_or_incompatible() {
        let cases: &[&[u8]] = &[
            br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO="audio"
video/1080p.m3u8
"##,
            br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO="audio",CODECS="avc1.640028,mp4a.40.2,vp8"
video/1080p.m3u8
"##,
            br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO="audio",CODECS="avc1.640028"
video/1080p.m3u8
"##,
        ];

        for body in cases {
            assert_eq!(
                selected_hls_master_output_container(body, 0),
                None,
                "missing/unknown codecs or an undeclared alternate-audio codec retain MKV"
            );
        }
    }

    #[test]
    fn hls_mp4_codec_classifier_accepts_known_sample_entry_families_only() {
        for codec in [
            "avc1.640028",
            "avc3.640028",
            "hvc1.1.6.L93.B0",
            "hev1.1.6.L93.B0",
            "dvh1.05.01",
            "av01.0.08M.08",
            "vp09.00.10.08",
            "mp4v.20.9",
            "avc1",
            "hvc1",
        ] {
            assert_eq!(
                hls_mp4_codec_kind(codec),
                Some(HlsMp4CodecKind::Video),
                "{codec}"
            );
        }
        for codec in ["mp4a.40.2", "ac-3", "ec-3", "alac", "fLaC"] {
            assert_eq!(
                hls_mp4_codec_kind(codec),
                Some(HlsMp4CodecKind::Audio),
                "{codec}"
            );
        }
        for codec in ["stpp.ttml.im1t", "wvtt"] {
            assert_eq!(
                hls_mp4_codec_kind(codec),
                Some(HlsMp4CodecKind::Subtitle),
                "{codec}"
            );
        }
        for codec in ["vp8", "vorbis", "theora", "mp4a", ""] {
            assert_eq!(hls_mp4_codec_kind(codec), None, "{codec}");
        }
    }

    #[test]
    fn hls_mp4_codec_classifier_accepts_extended_mp4_sample_entries() {
        for codec in ["vvc1", "vvi1", "vp08"] {
            assert_eq!(
                hls_mp4_codec_kind(codec),
                Some(HlsMp4CodecKind::Video),
                "{codec}"
            );
        }
        for codec in ["ac-4", "dtsc", "dtsh", "dtsl", "dtse", "mhm1"] {
            assert_eq!(
                hls_mp4_codec_kind(codec),
                Some(HlsMp4CodecKind::Audio),
                "{codec}"
            );
        }
    }

    #[test]
    fn hls_mp4_codec_classifier_keeps_unknown_sample_entries_unsupported() {
        for codec in ["opus", "vvc2", "ac-5", "dtsx", "mhm2", "vp10"] {
            assert_eq!(hls_mp4_codec_kind(codec), None, "{codec}");
        }
    }

    #[test]
    fn media_playlist_choice_uses_declared_bitrate_without_a_probe() {
        let plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-BITRATE:2000\n#EXTINF:4,\nseg0.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("media playlist with EXT-X-BITRATE should plan");
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/media.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMedia(Box::new(plan)),
        };
        let choices = lookup.choices();
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].bandwidth, Some(2_000_000));
        assert_eq!(choices[0].height, None);
        assert!(
            choices[0].label.contains("2.0 Mb/s"),
            "{}",
            choices[0].label
        );
    }

    #[test]
    fn media_playlist_choice_uses_probed_dimensions() {
        let mut plan = crate::manifest::plan_hls_media_playlist(
            "https://cdn.example.test/media.m3u8",
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg0.ts\n#EXT-X-ENDLIST\n",
        )
        .expect("media playlist should plan");
        plan.media_probe = Some(crate::manifest::MediaProbeInfo {
            width: 1280,
            height: 720,
            codec: Some("h264".to_string()),
            bandwidth_bps: Some(4_200_000),
        });
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/media.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMedia(Box::new(plan)),
        };
        let choices = lookup.choices();
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].label, "720p · 4.2 Mb/s · h264");
        assert_eq!(choices[0].height, Some(720));
        assert_eq!(choices[0].bandwidth, Some(4_200_000));
    }

    #[test]
    fn hls_video_rendition_selection_resolves_the_selected_angle() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Main",URI="video/main.m3u8",STABLE-RENDITION-ID="main"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID="angles",NAME="Camera B",URI="video/camera-b.m3u8",STABLE-RENDITION-ID="camera-b"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080,VIDEO="angles",AUDIO="audio",STABLE-VARIANT-ID="variant-1080"
video/combined.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("master playlist with alternate video angles");
        let selected_key = master
            .variants
            .iter()
            .zip(hls_variant_keys(&master.variants))
            .find_map(|(variant, key)| {
                (variant.video_rendition_name.as_deref() == Some("Camera B"))
                    .then(|| key.map(ManifestRepresentationKey::from))
                    .flatten()
            })
            .expect("Camera B has a stable selection key");
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };
        let choices = lookup.choices();
        assert_eq!(choices.len(), 2);
        assert!(
            choices
                .iter()
                .any(|choice| choice.label.starts_with("Camera B")),
            "the quality picker labels the selected camera angle"
        );
        let audio = lookup.audio_choices(&selected_key);
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].label, "en · English · Default");

        let source = lookup
            .selected_source(&selected_key, Some(&audio[0].key), None)
            .expect("the selected VIDEO rendition and audio track are valid");
        let plan = download_plan(lookup, &source).expect("selected angle download plan");
        let ManifestDownloadPlan::HlsMaster(plan) = plan else {
            panic!("expected an HLS master download plan");
        };
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/camera-b.m3u8"
        );
        assert_eq!(
            plan.audio_url.expect("associated audio playlist").as_str(),
            "https://cdn.example.test/audio/en.m3u8"
        );
    }

    #[test]
    fn hls_subtitle_selection_uses_stable_rendition_ids_and_language_preference() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8",STABLE-RENDITION-ID="subtitle-en"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,SUBTITLES="subs",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let video_key = ManifestRepresentationKey::from(
            hls_variant_keys(&master.variants)[0]
                .as_deref()
                .expect("stable video key"),
        );
        let subtitle_key = ManifestSubtitleKey::from(
            hls_subtitle_rendition_keys(&master.subtitle_renditions)[0]
                .as_deref()
                .expect("stable subtitle key"),
        );
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };

        let choices = lookup.subtitle_choices(&video_key);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].language.as_deref(), Some("en"));
        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, Some("en")),
            Some(0)
        );
        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, Some("off")),
            None
        );

        let source = lookup
            .selected_source(&video_key, None, Some(&subtitle_key))
            .expect("selected subtitle should be validated");
        let plan = download_plan(lookup, &source).expect("selected HLS subtitle plan");
        let ManifestDownloadPlan::HlsMaster(plan) = plan else {
            panic!("expected an HLS master plan");
        };
        assert_eq!(
            plan.subtitle_url.expect("selected subtitle URL").as_str(),
            "https://cdn.example.test/subs/en.m3u8"
        );
        assert_eq!(plan.subtitle_language.as_deref(), Some("en"));
    }

    #[test]
    fn dash_subtitle_selection_resolves_the_selected_text_representation() {
        let body = r#"<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" codecs="avc1.64001f"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="en">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <SegmentTemplate timescale="1" duration="5" initialization="sub-init.mp4" media="sub-$Number$.m4s"/>
      <Representation id="sub-en" bandwidth="1000" codecs="wvtt"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("valid static DASH presentation");
        let video_key = ManifestRepresentationKey::from(dash.video_representations[0].key.clone());
        let subtitle_key = ManifestSubtitleKey::from(dash.subtitle_representations[0].key.clone());
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash),
        };

        let choices = lookup.subtitle_choices(&video_key);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].language.as_deref(), Some("en"));
        assert_eq!(
            ManifestLookup::preferred_subtitle_choice_index(&choices, Some("en")),
            Some(0)
        );
        let source = lookup
            .selected_source(&video_key, None, Some(&subtitle_key))
            .expect("selected DASH subtitle should be validated");
        assert_eq!(source.output_container, Some(ManifestContainer::Mp4));
        let plan = download_plan(lookup, &source).expect("selected DASH subtitle plan");
        let ManifestDownloadPlan::Dash {
            subtitle: Some(subtitle),
            ..
        } = plan
        else {
            panic!("expected a DASH subtitle plan");
        };
        assert_eq!(
            subtitle.representation.representation_id.as_deref(),
            Some("sub-en")
        );

        let invalid_lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(
                crate::manifest::dash::parse_dash_manifest(
                    "https://cdn.example.test/manifest.mpd",
                    body,
                )
                .expect("valid static DASH presentation"),
            ),
        };
        let mut invalid_source = source;
        invalid_source.subtitle_key = Some(video_key.as_str().into());
        assert!(
            download_plan(invalid_lookup, &invalid_source).is_err(),
            "a video representation key must not be accepted as a subtitle key"
        );
    }

    #[test]
    fn download_plan_classifies_a_stale_hls_audio_rendition() {
        let mut source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, Some(0), None);
        source.audio_key = Some("missing-audio-rendition".into());
        source.hls_selection = None;

        let error = download_plan(hls_lookup(HLS_RESELECTION_PREVIEW), &source)
            .expect_err("a removed selected audio rendition must remain distinguishable");
        assert!(matches!(
            error,
            ManifestPlanError::HlsAudioRenditionUnavailable
        ));
    }

    #[test]
    fn download_plan_classifies_a_stale_hls_subtitle_rendition() {
        let mut source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, Some(0));
        source.subtitle_key = Some("missing-subtitle-rendition".into());
        source.hls_selection = None;

        let error = download_plan(hls_lookup(HLS_RESELECTION_PREVIEW), &source)
            .expect_err("a removed selected subtitle rendition must remain distinguishable");
        assert!(matches!(
            error,
            ManifestPlanError::HlsSubtitleRenditionUnavailable
        ));
    }

    #[test]
    fn dash_download_plan_retains_the_underlying_dash_error() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period duration="PT10S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate duration="5" media="video-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" codecs="avc1.64001f"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("valid static DASH presentation");
        let video_key = ManifestRepresentationKey::from(dash.video_representations[0].key.clone());
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash),
        };
        let mut source = lookup
            .selected_source(&video_key, None, None)
            .expect("selected DASH video");
        source.representation_key = "removed-video-representation".into();

        let error = download_plan(lookup, &source)
            .expect_err("a missing DASH representation must retain its error category");
        assert!(matches!(&error, ManifestPlanError::DashVideo(_)));
        assert_eq!(
            std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<crate::manifest::dash::DashError>()),
            Some(&crate::manifest::dash::DashError::UnsupportedAddressing)
        );
    }

    #[test]
    fn dash_output_container_uses_the_selected_representation_mime_type() {
        assert_eq!(
            dash_output_container(Some("video/mp2t")),
            Some(ManifestContainer::Ts)
        );
        assert_eq!(
            dash_output_container(Some("video/mp4")),
            Some(ManifestContainer::Mp4)
        );
        assert_eq!(
            dash_output_container(Some("application/mp4; codecs=avc1")),
            Some(ManifestContainer::Mp4)
        );
        assert_eq!(
            dash_output_container(Some("video/webm")),
            Some(ManifestContainer::Mkv)
        );
        assert_eq!(
            dash_output_container(Some("audio/webm; codecs=opus")),
            Some(ManifestContainer::Mkv)
        );
        assert_eq!(dash_output_container(None), None);
    }

    #[test]
    fn dash_webm_selection_plans_matroska_resources() {
        let body = r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S"><Period duration="PT4S"><AdaptationSet contentType="video" mimeType="video/webm" codecs="vp9"><SegmentTemplate timescale="1" duration="2" initialization="v-init.webm" media="v-$Number$.webm"/><Representation id="v1" bandwidth="1000000" width="1280" height="720"/></AdaptationSet><AdaptationSet contentType="audio" mimeType="audio/webm" codecs="opus" lang="en"><SegmentTemplate timescale="1" duration="2" initialization="a-init.webm" media="a-$Number$.webm"/><Representation id="a1" bandwidth="128000"/></AdaptationSet></Period></MPD>"#;
        let dash = crate::manifest::dash::parse_dash_manifest(
            "https://cdn.example.test/manifest.mpd",
            body,
        )
        .expect("static WebM DASH presentation");
        let video_key = ManifestRepresentationKey::from(dash.video_representations[0].key.clone());
        let audio_key = ManifestAudioKey::from(dash.audio_representations[0].key.clone());
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/manifest.mpd".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::Dash(dash),
        };
        let source = lookup
            .selected_source(&video_key, Some(&audio_key), None)
            .expect("WebM video and audio selection");
        assert_eq!(source.output_container, Some(ManifestContainer::Mkv));

        let plan = download_plan(lookup, &source).expect("WebM DASH download plan");
        let ManifestDownloadPlan::Dash { video, audio, .. } = plan else {
            panic!("expected a DASH download plan");
        };
        let video_segments: Vec<&str> = video
            .resources
            .iter()
            .filter(|resource| resource.kind == crate::manifest::dash::DashResourceKind::Segment)
            .map(|resource| resource.url.as_str())
            .collect();
        assert_eq!(
            video_segments,
            [
                "https://cdn.example.test/v-1.webm",
                "https://cdn.example.test/v-2.webm"
            ]
        );
        let audio = audio.expect("selected WebM audio");
        assert_eq!(
            audio
                .resources
                .iter()
                .filter(|resource| {
                    resource.kind == crate::manifest::dash::DashResourceKind::Segment
                })
                .count(),
            2
        );
    }

    #[test]
    fn direct_hls_media_source_carries_its_preview_container() {
        let body = br#"#EXTM3U
#EXT-X-TARGETDURATION:6
#EXTINF:6,
segment.ts
#EXT-X-ENDLIST
"#;
        let source_url = "https://cdn.example.test/stream.m3u8";
        let plan = crate::manifest::plan_hls_media_playlist(source_url, body)
            .expect("valid direct HLS media playlist");
        let lookup = ManifestLookup {
            source_url: source_url.to_string(),
            content_type_identified: true,
            manifest: NativeManifest::HlsMedia(Box::new(plan)),
        };
        let source = lookup
            .selected_source(&ManifestRepresentationKey::from("hls-media"), None, None)
            .expect("direct HLS source");
        assert_eq!(source.output_container, Some(ManifestContainer::Ts));
        assert!(
            source.content_type_identified,
            "a selected queue source must retain MIME-only protocol provenance"
        );
    }

    #[test]
    fn hls_download_plan_uses_the_selected_stable_video_and_audio_ids() {
        let body = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",STABLE-RENDITION-ID="rendition-en",URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,AUDIO="audio",STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let video_key = ManifestRepresentationKey::from(
            hls_variant_keys(&master.variants)[0]
                .as_deref()
                .expect("stable video key"),
        );
        let audio_key = ManifestAudioKey::from(
            hls_audio_rendition_keys(&master.audio_renditions)[0]
                .as_deref()
                .expect("stable audio key"),
        );
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };
        let source = lookup
            .selected_source(&video_key, Some(&audio_key), None)
            .expect("valid stable track selection");
        assert_eq!(
            source.output_container, None,
            "HLS master children are not fetched during preview; use the safe Matroska default"
        );

        let plan = download_plan(lookup, &source).expect("valid selected download plan");
        let ManifestDownloadPlan::HlsMaster(plan) = plan else {
            panic!("expected an HLS master plan");
        };
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/720.m3u8"
        );
        assert_eq!(
            plan.audio_url
                .expect("selected audio rendition URL")
                .as_str(),
            "https://cdn.example.test/audio/en.m3u8"
        );
        assert!(plan.subtitle_url.is_none());
    }

    #[test]
    fn download_plan_rejects_a_stale_hls_track_selection() {
        let body = br#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=1280x720,STABLE-VARIANT-ID="variant-720"
video/720.m3u8
"#;
        let master = crate::manifest::parse_hls_master_playlist(
            "https://cdn.example.test/master.m3u8",
            body,
        )
        .expect("valid HLS master playlist");
        let lookup = ManifestLookup {
            source_url: "https://cdn.example.test/master.m3u8".to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(master)),
        };
        let source = ManifestSource {
            url: lookup.source_url.clone(),
            kind: ManifestKind::Hls,
            authenticated_manifest_hint: false,
            content_type_identified: false,
            representation_key: "hls-variant-00000000000000000000000000000000".into(),
            output_container: None,
            audio_key: None,
            subtitle_key: None,
            subtitle_language: None,
            hls_selection: None,
        };

        assert!(matches!(
            download_plan(lookup, &source),
            Err(ManifestPlanError::HlsVariantUnavailable)
        ));
    }

    const HLS_RESELECTION_PREVIEW: &[u8] = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,AUDIO="audio",SUBTITLES="subs",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,AUDIO="audio",SUBTITLES="subs",CODECS="avc1.4D401F,mp4a.40.2"
video/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=854x480,AUDIO="audio",SUBTITLES="subs",CODECS="avc1.4D401E,mp4a.40.2"
video/480.m3u8
"##;

    fn hls_lookup(body: &[u8]) -> ManifestLookup {
        let source_url = "https://cdn.example.test/master.m3u8";
        ManifestLookup {
            source_url: source_url.to_string(),
            content_type_identified: false,
            manifest: NativeManifest::HlsMaster(Box::new(
                crate::manifest::parse_hls_master_playlist(source_url, body)
                    .expect("valid HLS master playlist"),
            )),
        }
    }

    fn selected_hls_source(
        body: &[u8],
        variant_index: usize,
        audio_index: Option<usize>,
        subtitle_index: Option<usize>,
    ) -> ManifestSource {
        let lookup = hls_lookup(body);
        let NativeManifest::HlsMaster(master) = &lookup.manifest else {
            unreachable!("hls_lookup always builds an HLS master");
        };
        let video_key = ManifestRepresentationKey::from(
            hls_variant_keys(&master.variants)[variant_index]
                .as_deref()
                .expect("variant identity"),
        );
        let audio_key = audio_index.map(|index| {
            ManifestAudioKey::from(
                hls_audio_rendition_keys(&master.audio_renditions)[index]
                    .as_deref()
                    .expect("audio identity"),
            )
        });
        let subtitle_key = subtitle_index.map(|index| {
            ManifestSubtitleKey::from(
                hls_subtitle_rendition_keys(&master.subtitle_renditions)[index]
                    .as_deref()
                    .expect("subtitle identity"),
            )
        });
        lookup
            .selected_source(&video_key, audio_key.as_ref(), subtitle_key.as_ref())
            .expect("selected HLS tracks are valid")
    }

    fn hls_master_plan(
        body: &[u8],
        source: &ManifestSource,
    ) -> Result<HlsMasterDownloadPlan, ManifestPlanError> {
        match download_plan(hls_lookup(body), source)? {
            ManifestDownloadPlan::HlsMaster(plan) => Ok(*plan),
            _ => panic!("expected an HLS master download plan"),
        }
    }

    #[test]
    fn hls_download_plan_keeps_an_unchanged_variant_selection() {
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, None);
        let plan = hls_master_plan(HLS_RESELECTION_PREVIEW, &source)
            .expect("unchanged master keeps the selection");
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/1080.m3u8"
        );
    }

    #[test]
    fn hls_download_plan_estimates_from_average_bandwidth() {
        let body = br##"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1630685,AVERAGE-BANDWIDTH=792011,RESOLUTION=1280x720,CODECS="avc1.64001F,mp4a.40.2"
video/720.m3u8
"##;
        let source = selected_hls_source(body, 0, None, None);
        let plan = hls_master_plan(body, &source).expect("selected HLS variant keeps its estimate");
        assert_eq!(
            plan.video_bandwidth, 792011,
            "a size estimate must use the declared average, not the peak bandwidth"
        );
    }

    #[test]
    fn hls_selection_hint_survives_queue_serialization() {
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, Some(0), Some(0));
        let encoded = serde_json::to_value(&source).expect("serialize selected HLS source");
        let restored: ManifestSource =
            serde_json::from_value(encoded).expect("restore selected HLS source");
        assert!(restored.hls_selection.is_some());
        assert_eq!(restored.hls_selection, source.hls_selection);
    }

    #[test]
    fn hls_download_plan_falls_back_to_the_closest_variant_at_or_below() {
        let fresh = br##"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=2560x1440,CODECS="avc1.640032,mp4a.40.2"
video/1440.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS="avc1.4D401F,mp4a.40.2"
video/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=854x480,CODECS="avc1.4D401E,mp4a.40.2"
video/480.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, None);
        let plan = hls_master_plan(fresh, &source)
            .expect("a removed 1080p variant re-selects the closest 720p");
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/720.m3u8",
            "1440p is above the previewed height and must not be chosen"
        );
    }

    #[test]
    fn hls_download_plan_reidentifies_a_variant_with_changed_attributes() {
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6500000,RESOLUTION=1920x1080,AUDIO="audio",SUBTITLES="subs",CODECS="avc1.64002A,mp4a.40.2"
video/1080-refreshed.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,AUDIO="audio",SUBTITLES="subs",CODECS="avc1.4D401F,mp4a.40.2"
video/720.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, None);
        let plan = hls_master_plan(fresh, &source)
            .expect("same resolution, codec family and groups re-identify the variant");
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/1080-refreshed.m3u8"
        );
    }

    #[test]
    fn hls_download_plan_prefers_the_previewed_codec_family_at_equal_height() {
        let fresh = br##"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080,CODECS="hvc1.1.6.L120.B0,mp4a.40.2"
video/1080-hevc.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2"
video/1080-h264.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, None);
        let plan = hls_master_plan(fresh, &source)
            .expect("equal-height variants prefer the previewed codec family");
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/1080-h264.m3u8"
        );
    }

    #[test]
    fn hls_download_plan_never_reselects_an_audio_only_variant_for_a_video_hint() {
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,AUDIO="audio",SUBTITLES="subs",CODECS="avc1.4D401F,mp4a.40.2"
video/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=128000,AUDIO="audio",SUBTITLES="subs",CODECS="mp4a.40.2"
audio/only.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, None);
        let plan = hls_master_plan(fresh, &source)
            .expect("a removed 1080p variant re-selects the closest 720p");
        assert_eq!(
            plan.video_url.as_str(),
            "https://cdn.example.test/video/720.m3u8",
            "a variant without RESOLUTION must not satisfy the 1080p hint"
        );
    }

    #[test]
    fn hls_download_plan_rejects_a_video_less_variant_for_a_codec_only_video_hint() {
        let preview = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,AUDIO="audio",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
"##;
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=128000,AUDIO="audio",CODECS="mp4a.40.2"
audio/only.m3u8
"##;
        let source = selected_hls_source(preview, 0, None, None);
        let error = hls_master_plan(fresh, &source)
            .expect_err("an audio-only variant must not stand in for the video hint");
        assert!(
            error.to_string().contains("variant is no longer available"),
            "{error}"
        );
    }

    #[test]
    fn hls_download_plan_reidentifies_an_audio_rendition_with_changed_attributes() {
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en-US",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en-refreshed.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,AUDIO="audio",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, Some(0), None);
        let plan = hls_master_plan(fresh, &source)
            .expect("group, name and language primary subtag re-identify the audio");
        assert_eq!(
            plan.audio_url.expect("audio rendition").as_str(),
            "https://cdn.example.test/audio/en-refreshed.m3u8"
        );
    }

    #[test]
    fn hls_download_plan_rejects_a_genuinely_absent_audio_rendition() {
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="Other",LANGUAGE="zz",DEFAULT=YES,AUTOSELECT=YES,URI="audio/other.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,AUDIO="audio",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, Some(0), None);
        let error = hls_master_plan(fresh, &source).expect_err("removed audio must fail");
        assert!(
            error
                .to_string()
                .contains("audio rendition is no longer available"),
            "{error}"
        );
    }

    #[test]
    fn hls_download_plan_never_substitutes_another_audio_group() {
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-en",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-fr",NAME="French",LANGUAGE="fr",DEFAULT=YES,AUTOSELECT=YES,URI="audio/fr.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,AUDIO="audio-fr",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
"##;
        let preview = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-en",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio-fr",NAME="French",LANGUAGE="fr",DEFAULT=YES,AUTOSELECT=YES,URI="audio/fr.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,AUDIO="audio-en",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
"##;
        let source = selected_hls_source(preview, 0, Some(0), None);
        let error =
            hls_master_plan(fresh, &source).expect_err("another audio group must not be used");
        assert!(
            error
                .to_string()
                .contains("audio rendition is no longer available"),
            "{error}"
        );
    }

    #[test]
    fn hls_download_plan_rejects_a_genuinely_absent_subtitle_rendition() {
        let fresh = br##"#EXTM3U
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="Other",LANGUAGE="zz",DEFAULT=YES,AUTOSELECT=YES,URI="subs/other.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,SUBTITLES="subs",CODECS="avc1.640028,mp4a.40.2"
video/1080.m3u8
"##;
        let source = selected_hls_source(HLS_RESELECTION_PREVIEW, 0, None, Some(0));
        let error = hls_master_plan(fresh, &source).expect_err("removed subtitle must fail");
        assert!(
            error
                .to_string()
                .contains("subtitle rendition is no longer available"),
            "{error}"
        );
    }
}
