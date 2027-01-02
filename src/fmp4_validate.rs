//! Structural validation of a staged fMP4/CMAF input before the muxer runs.
//!
//! A structurally broken fMP4 rendition reaches FFmpeg, which reports the whole
//! file only as "invalid data found when processing input" — naming neither the
//! box nor the fault. `transmux::validate` walks the ISOBMFF box tree of an
//! initialization and media segment and reports conformance issues by check
//! identifier, so the failure can name what is actually wrong.
//!
//! Scope is deliberately narrow and diagnostic: the staged input handed to the
//! muxer is checked once (its initialization segment and, when it is cheap, the
//! first media fragment), nothing else about the download path changes, and a
//! validation that cannot run — an unreadable file, a container the validator
//! is not about, a fragment larger than the read window — is skipped rather
//! than turned into a failed download.

use std::path::Path;

use isobmff::box_types::{BOX_TYPE_SIZE, BoxItem, BoxIter};
use transmux::validate::{ConformanceIssue, SegmentOrigin, Severity};

/// Bytes read from a staged input for structural validation.
///
/// A staged fMP4 track is an initialization segment followed by media
/// fragments. One fragment is the most that is judged: the box walk has to see
/// the whole box to decide anything about it, and reading more would put the
/// bytes of every fragment a user downloads through the validator.
const VALIDATION_WINDOW_BYTES: usize = 8 * 1024 * 1024;

const FTYP: [u8; BOX_TYPE_SIZE] = *b"ftyp";
const STYP: [u8; BOX_TYPE_SIZE] = *b"styp";
const MOOV: [u8; BOX_TYPE_SIZE] = *b"moov";
const MOOF: [u8; BOX_TYPE_SIZE] = *b"moof";
const MDAT: [u8; BOX_TYPE_SIZE] = *b"mdat";

/// A structural defect that would otherwise surface as an FFmpeg mux failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedFmp4Defect {
    /// The validator's stable dotted check identifier (e.g. `init.mvhd.missing`).
    code: &'static str,
    /// The validator's explanation, carrying the offending values.
    detail: String,
}

impl StagedFmp4Defect {
    /// The user-facing message: a translated sentence naming the check and its
    /// detail, so the failure can be reported and acted on.
    pub(crate) fn message(&self) -> String {
        gettextrs::gettext("The staged fMP4 input is structurally invalid ({code}): {detail}")
            .replace("{code}", self.code)
            .replace("{detail}", &self.detail)
    }
}

/// Structurally validate a staged fMP4 input, returning the first defect that
/// would make the muxer fail.
///
/// `None` means "nothing to report": the file is not ISO BMFF, the bytes on
/// hand cannot answer the question, or the file cannot be read. Validation is
/// diagnostic only, so a validator that cannot run never fails a download.
pub(crate) async fn staged_fmp4_defect(path: &Path) -> Option<StagedFmp4Defect> {
    let (bytes, complete) = read_validation_window(path).await?;
    fmp4_defect(&bytes, complete)
}

/// Read at most [`VALIDATION_WINDOW_BYTES`] of a staged regular file.
///
/// Returns the bytes and whether they are the whole file. Any I/O failure or
/// special file yields `None`: the caller skips validation.
async fn read_validation_window(path: &Path) -> Option<(Vec<u8>, bool)> {
    use tokio::io::AsyncReadExt as _;

    let file = crate::bounded_file::open_regular_file_no_follow_async(path)
        .await
        .ok()?;
    let mut bytes = Vec::new();
    file.take(VALIDATION_WINDOW_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    let mut complete = true;
    if bytes.len() > VALIDATION_WINDOW_BYTES {
        bytes.truncate(VALIDATION_WINDOW_BYTES);
        complete = false;
    }
    Some((bytes, complete))
}

/// The first blocking defect in one staged input, or `None` when it is not
/// fMP4, is sound, or cannot be judged.
fn fmp4_defect(bytes: &[u8], complete: bool) -> Option<StagedFmp4Defect> {
    let boxes = top_level_boxes(bytes);
    let first = boxes.first()?;
    // `ftyp` opens an initialization (or combined initialization + media)
    // file, `styp` a bare media segment. Any other opening box is a container
    // this validator is not about.
    if !matches!(first.four_cc(), FTYP | STYP) {
        return None;
    }

    if first.four_cc() == FTYP
        && let Some(defect) = init_defect(bytes, &boxes, complete)
    {
        return Some(defect);
    }
    media_defect(bytes, &boxes, complete)
}

/// Judge the initialization segment (everything through the `moov` box).
fn init_defect(bytes: &[u8], boxes: &[BoxItem<'_>], complete: bool) -> Option<StagedFmp4Defect> {
    match boxes.iter().find(|item| item.four_cc() == MOOV) {
        // The whole `moov` is in the window: judge the segment through it.
        Some(moov) => first_blocking(transmux::validate::validate_init_segment(
            &bytes[..moov.end],
        )),
        // No `moov` in a window that holds the whole file: the segment has no
        // initialization box at all, which the validator reports itself.
        None if complete => first_blocking(transmux::validate::validate_init_segment(bytes)),
        // A truncated window cannot say whether the `moov` is missing.
        None => None,
    }
}

/// Judge the first media fragment (`moof` and the `mdat` it addresses).
fn media_defect(bytes: &[u8], boxes: &[BoxItem<'_>], complete: bool) -> Option<StagedFmp4Defect> {
    let index = boxes.iter().position(|item| item.four_cc() == MOOF)?;
    let moof = boxes.get(index)?;
    let span_end = match boxes[index + 1..]
        .iter()
        .find(|item| item.four_cc() == MDAT)
    {
        Some(mdat) => mdat.end,
        // A fragment whose `mdat` never arrives, in a window that holds the
        // whole file, is judged on its own bytes.
        None if complete => bytes.len(),
        // The window cut the fragment in half: nothing to report.
        None => return None,
    };
    let limits = isobmff::Limits::for_profile(broadcast_core::Profile::Server);
    first_blocking(transmux::validate::validate_media_segment(
        &bytes[moof.start..span_end],
        SegmentOrigin::External,
        &limits,
    ))
}

/// The complete top-level boxes of the window, in file order.
///
/// The strict walk stops at the first box the window cannot hold whole, so
/// every item's `start..end` lies inside `bytes`. Malformed input yields the
/// boxes before the fault, never a panic.
fn top_level_boxes(bytes: &[u8]) -> Vec<BoxItem<'_>> {
    BoxIter::new(bytes).map_while(|step| step.ok()).collect()
}

/// The first issue that blocks muxing.
///
/// The validator also reports SHOULD-level conventions that real writers omit
/// and FFmpeg muxes without complaint (`media.tfdt.missing`,
/// `media.tfhd.default-base-is-moof`); only the checks below describe a box
/// tree a muxer cannot read, so only those fail a download here.
fn first_blocking(issues: Vec<ConformanceIssue>) -> Option<StagedFmp4Defect> {
    issues
        .into_iter()
        .find(|issue| issue.severity == Severity::Error && blocks_muxing(issue.code))
        .map(|issue| StagedFmp4Defect {
            code: issue.code,
            detail: issue.message,
        })
}

/// Whether a failing check describes a box tree no muxer can read.
fn blocks_muxing(code: &str) -> bool {
    matches!(
        code,
        "init.ftyp.missing"
            | "init.ftyp.not-first"
            | "init.moov.missing"
            | "init.mvhd.missing"
            | "init.trak.missing"
            | "init.trak.incomplete"
            | "media.moof.missing"
            | "media.mfhd.missing"
            | "media.traf.missing"
            | "media.tfhd.missing"
            | "media.trun.missing"
            | "media.mdat.missing"
            | "media.mdat.orphan"
            | "media.mdat.overrun"
    )
}
