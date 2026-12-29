use super::{
    EngineMsg, ManifestRunError, Resource, build_resource_request, resource_status_error,
    validate_byte_range_response, validate_resource_response,
};
use crate::manifest::ManifestByteRange;

const REQUESTED: ManifestByteRange = ManifestByteRange {
    offset: 10,
    length: 5,
};

#[test]
fn non_transient_http_resource_rejections_keep_extractor_fallback_eligible() {
    for status in [
        reqwest::StatusCode::UNAUTHORIZED,
        reqwest::StatusCode::FORBIDDEN,
        reqwest::StatusCode::NOT_FOUND,
        reqwest::StatusCode::GONE,
    ] {
        let error = resource_status_error(status);
        assert!(
            matches!(&error, ManifestRunError::Unsupported(_)),
            "HTTP {status} should reject the native attempt without retrying"
        );
        assert!(
            matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
            "HTTP {status} should allow yt-dlp fallback"
        );
    }
}

#[test]
fn reports_http_status_for_rejected_range_requests() {
    let forbidden = validate_byte_range_response(
        reqwest::StatusCode::FORBIDDEN,
        None,
        REQUESTED,
        "a byte-range segment",
    )
    .expect_err("403 must reject the native range transfer");
    assert!(matches!(
        &forbidden,
        ManifestRunError::Unsupported(message)
            if message.contains("HTTP 403") && message.contains("bytes 10-14")
    ));
    assert!(matches!(
        forbidden.into_engine_message(),
        EngineMsg::ManifestFallback(_)
    ));

    let ignored = validate_byte_range_response(
        reqwest::StatusCode::OK,
        None,
        REQUESTED,
        "a byte-range segment",
    )
    .expect_err("200 means the server ignored the Range request");
    assert!(matches!(
        ignored,
        ManifestRunError::Unsupported(message)
            if message.contains("HTTP 200") && message.contains("expected HTTP 206")
    ));
}

#[test]
fn preserves_retry_classification_for_transient_range_statuses() {
    let error = validate_byte_range_response(
        reqwest::StatusCode::SERVICE_UNAVAILABLE,
        None,
        REQUESTED,
        "an HLS byte range",
    )
    .expect_err("503 must remain retryable");
    assert!(matches!(
        error,
        ManifestRunError::Retryable(message)
            if message.contains("HTTP 503") && message.contains("bytes 10-14")
    ));
}

#[test]
fn distinguishes_missing_and_mismatched_content_range() {
    let missing = validate_byte_range_response(
        reqwest::StatusCode::PARTIAL_CONTENT,
        None,
        REQUESTED,
        "a byte-range segment",
    )
    .expect_err("206 without Content-Range is invalid");
    assert!(matches!(
        missing,
        ManifestRunError::Unsupported(message)
            if message.contains("HTTP 206") && message.contains("missing Content-Range")
    ));

    let mismatched = validate_byte_range_response(
        reqwest::StatusCode::PARTIAL_CONTENT,
        Some("bytes 0-4/100"),
        REQUESTED,
        "a byte-range segment",
    )
    .expect_err("206 for a different range is invalid");
    assert!(matches!(
        mismatched,
        ManifestRunError::Unsupported(message)
            if message.contains("HTTP 206") && message.contains("invalid or mismatched Content-Range")
    ));
}

#[test]
fn unrequested_partial_content_is_fallback_eligible_for_all_resource_paths() {
    for description in ["stream segment", "HLS fragment"] {
        let error = validate_resource_response(
            reqwest::StatusCode::PARTIAL_CONTENT,
            None,
            Some(5),
            None,
            description,
            "a byte-range segment",
        )
        .expect_err("206 without a requested range must be rejected");
        assert!(
            matches!(&error, ManifestRunError::Unsupported(_)),
            "{description}: {error:?}"
        );
        assert!(
            matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
            "{description}: 206 must permit extractor fallback"
        );
    }
}

#[test]
fn declared_resource_size_limit_has_the_same_fallback_classification() {
    let too_large = super::MAX_RESOURCE_BYTES + 1;
    for description in ["stream segment", "HLS fragment"] {
        let error = validate_resource_response(
            reqwest::StatusCode::OK,
            None,
            Some(too_large),
            None,
            description,
            "a byte-range segment",
        )
        .expect_err("an oversized resource must be rejected");
        assert!(
            matches!(&error, ManifestRunError::Unsupported(_)),
            "{description}: {error:?}"
        );
        assert!(
            matches!(error.into_engine_message(), EngineMsg::ManifestFallback(_)),
            "{description}: oversized response must permit extractor fallback"
        );
    }
}

#[test]
fn resource_request_builder_sets_the_same_range_header() {
    let resource = Resource {
        url: url::Url::parse("https://example.invalid/media.m4s").unwrap(),
        range: Some(REQUESTED),
        filename: "media.m4s".to_string(),
        key: false,
    };
    let request = build_resource_request(&reqwest::Client::new(), &resource, "stream segment")
        .expect("valid byte range")
        .build()
        .expect("valid request");
    assert_eq!(
        request.headers().get(reqwest::header::RANGE).unwrap(),
        "bytes=10-14"
    );
}

#[test]
fn resource_request_builder_rejects_empty_ranges_consistently() {
    let resource = Resource {
        url: url::Url::parse("https://example.invalid/media.m4s").unwrap(),
        range: Some(ManifestByteRange {
            offset: 0,
            length: 0,
        }),
        filename: "media.m4s".to_string(),
        key: false,
    };
    let error = match build_resource_request(&reqwest::Client::new(), &resource, "HLS fragment")
    {
        Err(error) => error,
        Ok(_) => panic!("empty ranges must be rejected"),
    };
    assert!(matches!(error, ManifestRunError::Unsupported(_)));
}

#[test]
fn accepts_matching_content_range() {
    assert!(
        validate_byte_range_response(
            reqwest::StatusCode::PARTIAL_CONTENT,
            Some("bytes 10-14/100"),
            REQUESTED,
            "a byte-range segment",
        )
        .is_ok()
    );
}
