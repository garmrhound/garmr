use super::*;

// --- Scenario 22 & #85 spellings ---

#[test]
fn different_spellings_match_exact_grant_and_preserve_as_sent() {
    // Arrange
    let grant = ResourceGrant::parse("x://host/a~b").unwrap();

    // Act
    let upper_hex = ResourceUri::parse("x://Host/a%7Eb").unwrap();
    let lower_hex = ResourceUri::parse("x://HOST/a%7eb").unwrap();
    let other = ResourceUri::parse("x://host/a~c").unwrap();

    // Assert
    assert_eq!(upper_hex.as_sent(), "x://Host/a%7Eb");
    assert_eq!(upper_hex.normalised(), "x://host/a~b");
    assert_eq!(lower_hex.as_sent(), "x://HOST/a%7eb");
    assert_eq!(lower_hex.normalised(), "x://host/a~b");
    assert!(grant.matches(&upper_hex));
    assert!(grant.matches(&lower_hex));
    assert!(!grant.matches(&other));
}

#[test]
fn grant_pattern_itself_is_normalised_before_matching() {
    // Arrange
    let grant = ResourceGrant::parse("X://Host/a%7Eb").unwrap();
    let uri = ResourceUri::parse("x://host/a~b").unwrap();

    // Act + Assert
    assert_eq!(grant.normalised(), "x://host/a~b");
    assert!(!grant.is_prefix());
    assert!(grant.matches(&uri));
}

// --- RFC 3986 section 6.2.2 normalisation ---

#[test]
fn scheme_and_host_are_lowercased_including_decoded_unreserved_host_chars() {
    // Arrange + Act
    let uri = ResourceUri::parse("HTTPS://Ex%41mple.COM:8443/Path/File").unwrap();

    // Assert
    assert_eq!(uri.as_sent(), "HTTPS://Ex%41mple.COM:8443/Path/File");
    assert_eq!(uri.normalised(), "https://example.com:8443/Path/File");
}

#[test]
fn ipv6_host_literal_is_lowercased() {
    // Arrange + Act
    let uri = ResourceUri::parse("HTTP://[2001:DB8::1]:8080/Docs").unwrap();

    // Assert
    assert_eq!(uri.normalised(), "http://[2001:db8::1]:8080/Docs");
}

#[test]
fn non_unreserved_percent_encodings_get_uppercase_hex_and_unreserved_decode() {
    // Arrange: %20 (space) and %3a (':') and %2a ('*') are not unreserved;
    // %41 ('A'), %7a ('z'), %30 ('0'), %2d ('-'), %2e ('.'), %5f ('_'), %7e ('~') are.
    let raw = "file:///docs/%41%7a%30%2d%2e%5f%7e%20%3a%2a";

    // Act
    let uri = ResourceUri::parse(raw).unwrap();

    // Assert
    assert_eq!(uri.as_sent(), raw);
    assert_eq!(uri.normalised(), "file:///docs/Az0-._~%20%3A%2A");
}

#[test]
fn query_and_fragment_are_normalised_without_further_decoding() {
    // Arrange
    let raw = "x://Host/docs/a.md?k=v%7e1&eq=%3d&plus=a+b#Sec%7e%2a";

    // Act
    let uri = ResourceUri::parse(raw).unwrap();

    // Assert
    assert_eq!(uri.as_sent(), raw);
    assert_eq!(
        uri.normalised(),
        "x://host/docs/a.md?k=v~1&eq=%3D&plus=a+b#Sec~%2A"
    );
}

#[test]
fn userinfo_preserves_case_while_host_is_lowercased() {
    // Arrange + Act
    let uri = ResourceUri::parse("sftp://Alice%7e1@Host.Example/path").unwrap();

    // Assert
    assert_eq!(uri.normalised(), "sftp://Alice~1@host.example/path");
}

#[test]
fn scheme_without_authority_is_accepted_and_normalised() {
    // Arrange + Act
    let uri = ResourceUri::parse("URN:ISBN:0451450523%7e1").unwrap();

    // Assert
    assert_eq!(uri.normalised(), "urn:ISBN:0451450523~1");
}

// --- Scenario 20: all 9 refused URIs ---

#[test]
fn scenario_20_plain_parent_dot_segment_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/../secrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DotSegment);
    assert_eq!(err.rule(), "dot_segment");
}

#[test]
fn scenario_20_percent_encoded_parent_dot_segment_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/%2e%2e/secrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DotSegment);
}

#[test]
fn scenario_20_encoded_slash_after_dots_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/..%2fsecrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::EncodedSlash);
    assert_eq!(err.rule(), "encoded_slash");
}

#[test]
fn scenario_20_plain_current_dot_segment_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/./a.md").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DotSegment);
}

#[test]
fn scenario_20_doubly_encoded_dot_segment_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/%252e%252e/secrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DoubleEncoding);
    assert_eq!(err.rule(), "double_encoding");
}

#[test]
fn scenario_20_doubly_encoded_letter_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/a%2541.md").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DoubleEncoding);
}

#[test]
fn scenario_20_double_encoding_revealed_only_by_normalisation_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/%25%32%45%25%32%45/secrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DoubleEncoding);
}

#[test]
fn scenario_20_encoded_slash_double_encoding_revealed_by_normalisation_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/%25%32%46secrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::DoubleEncoding);
}

#[test]
fn scenario_20_encoded_slash_in_query_is_refused() {
    // Arrange + Act
    let err = ResourceUri::parse("file:///docs/a.md?p=..%2Fsecrets").unwrap_err();

    // Assert
    assert_eq!(err, UriError::EncodedSlash);
}

// --- Additional refusal edge cases ---

#[test]
fn mixed_and_trailing_dot_segments_are_refused() {
    // Arrange
    let cases = [
        "file:///docs/.%2e/secrets",
        "file:///docs/%2E./secrets",
        "file:///docs/%2e/a.md",
        "file:///docs/.",
        "file:///docs/..",
        "urn:a/./b",
    ];

    // Act + Assert
    for raw in cases {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::DotSegment),
            "expected DotSegment for {raw}"
        );
    }
}

#[test]
fn filenames_containing_dots_that_are_not_dot_segments_are_allowed() {
    // Arrange
    let cases = [
        "file:///docs/a.md",
        "file:///docs/.hidden",
        "file:///docs/..foo",
        "file:///docs/a..b",
        "file:///docs/...",
        "file:///docs/a.md?rel=..#..",
    ];

    // Act + Assert
    for raw in cases {
        assert!(
            ResourceUri::parse(raw).is_ok(),
            "expected Ok for legitimate dots in {raw}"
        );
    }
}

#[test]
fn encoded_backslash_and_fragment_encoded_slash_are_refused() {
    // Arrange
    let cases = [
        "file:///docs/a%5cb",
        "file:///docs/a%5Cb",
        "file:///docs/a.md?p=a%5Cb",
        "file:///docs/a.md#a%2Fb",
        "file:///docs/a.md#a%5cb",
        "x://host%2fname/a",
    ];

    // Act + Assert
    for raw in cases {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::EncodedSlash),
            "expected EncodedSlash for {raw}"
        );
    }
}

#[test]
fn double_encoding_in_query_fragment_or_half_encoded_is_refused() {
    // Arrange
    let cases = [
        "file:///docs/a.md?q=100%2541",
        "file:///docs/a.md#100%2541",
        "file:///docs/%252%45/a",
        "file:///docs/%25%32e/a",
    ];

    // Act + Assert
    for raw in cases {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::DoubleEncoding),
            "expected DoubleEncoding for {raw}"
        );
    }
}

#[test]
fn literal_encoded_percent_not_followed_by_two_hex_digits_is_allowed() {
    // Arrange
    let cases = [
        "file:///docs/100%25.md",
        "file:///docs/100%25_off.md",
        "file:///docs/a.md?q=100%25",
        "file:///docs/a.md?q=100%25g1",
    ];

    // Act + Assert
    for raw in cases {
        assert!(
            ResourceUri::parse(raw).is_ok(),
            "expected Ok for literal %25 without two hex digits: {raw}"
        );
    }
}

#[test]
fn unreadable_uris_are_refused_without_echoing_the_uri() {
    // Arrange
    let cases = [
        "",
        "/docs/a.md",
        "1scheme://host/a",
        "ht!tp://host/a",
        "file:///docs/a%2",
        "file:///docs/a%",
        "file:///docs/a%ZZ",
        "file:///docs/a b",
        "file:///docs/a\nb",
        "file:///docs/a\tb",
        "file:///docs/a\0b",
        "file:///docs/a\\b",
        "file:///docs/caf\u{00e9}",
        "http://host:abc/a",
        "http://[::1/a",
        "http://a@b@host/a",
        "file:///docs/a#b#c",
    ];

    // Act + Assert
    for raw in cases {
        let err = ResourceUri::parse(raw).unwrap_err();
        assert_eq!(err, UriError::Unreadable, "expected Unreadable for {raw:?}");
        assert_eq!(err.rule(), "unreadable");
        if !raw.is_empty() {
            assert!(
                !err.to_string().contains(raw),
                "error display must never echo URI {raw:?}"
            );
        }
    }
}

// --- Grant pattern validation ---

#[test]
fn refused_shapes_are_also_refused_on_grant_patterns() {
    // Arrange + Act + Assert
    assert_eq!(
        ResourceGrant::parse("file:///docs/../secrets"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/%2e%2e/"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/%2f"),
        Err(UriError::EncodedSlash)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/%252e/"),
        Err(UriError::DoubleEncoding)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/%25%32%45/"),
        Err(UriError::DoubleEncoding)
    );
    assert_eq!(
        ResourceGrant::parse("/no-scheme/"),
        Err(UriError::Unreadable)
    );
}

// --- Grant matching ---

#[test]
fn prefix_grant_matches_only_uris_starting_with_slash_ended_prefix() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/").unwrap();
    let inside = ResourceUri::parse("file:///docs/a.md").unwrap();
    let nested = ResourceUri::parse("file:///docs/sub/b.md").unwrap();
    let exact_dir = ResourceUri::parse("file:///docs/").unwrap();
    let sibling = ResourceUri::parse("file:///docs2/a.md").unwrap();
    let without_slash = ResourceUri::parse("file:///docs").unwrap();
    let other = ResourceUri::parse("file:///secrets/a.md").unwrap();

    // Act + Assert
    assert!(grant.is_prefix());
    assert!(grant.matches(&inside));
    assert!(grant.matches(&nested));
    assert!(grant.matches(&exact_dir));
    assert!(!grant.matches(&sibling));
    assert!(!grant.matches(&without_slash));
    assert!(!grant.matches(&other));
}

#[test]
fn exact_grant_requires_byte_for_byte_match_after_normalisation() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/a.md").unwrap();
    let same = ResourceUri::parse("file:///docs/a.md").unwrap();
    let encoded_dot = ResourceUri::parse("file:///docs/a%2emd").unwrap();
    let longer = ResourceUri::parse("file:///docs/a.md.bak").unwrap();
    let with_query = ResourceUri::parse("file:///docs/a.md?x=1").unwrap();

    // Act + Assert
    assert!(!grant.is_prefix());
    assert!(grant.matches(&same));
    assert!(grant.matches(&encoded_dot));
    assert!(!grant.matches(&longer));
    assert!(!grant.matches(&with_query));
}

// --- Template filtering (ADR 0009 section 3 & Scenario 20) ---

#[test]
fn scenario_20_prefix_grant_keeps_matching_template_and_drops_unrelated() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/").unwrap();

    // Act + Assert
    assert!(matches_template(&grant, "file:///docs/{name}"));
    assert!(grant.matches_template("file:///docs/{name}"));
    assert!(!matches_template(&grant, "file:///secrets/{name}"));
}

#[test]
fn prefix_grant_keeps_broader_narrower_and_partial_segment_templates() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/").unwrap();

    // Act + Assert
    assert!(matches_template(&grant, "file:///{dir}/{name}"));
    assert!(matches_template(&grant, "file:///docs/sub/{name}"));
    assert!(matches_template(&grant, "file:///doc{s}/{name}"));
    assert!(!matches_template(&grant, "file:///docs2/{name}"));
}

#[test]
fn exact_grant_keeps_template_whose_fixed_prefix_prefixes_it() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/a.md").unwrap();

    // Act + Assert
    assert!(matches_template(&grant, "file:///docs/{name}"));
    assert!(matches_template(&grant, "file:///docs/a.{ext}"));
    assert!(!matches_template(&grant, "file:///docs/sub/{name}"));
    assert!(!matches_template(&grant, "file:///secrets/{name}"));
}

#[test]
fn template_fixed_prefix_is_normalised_before_matching() {
    // Arrange
    let grant = ResourceGrant::parse("x://host/a~b").unwrap();

    // Act + Assert
    assert!(matches_template(&grant, "X://Host/a%7E{tail}"));
    assert!(!matches_template(&grant, "X://Host/z%7E{tail}"));
}

#[test]
fn template_without_variable_must_match_as_literal_uri() {
    // Arrange
    let exact = ResourceGrant::parse("file:///docs/a.md").unwrap();
    let prefix = ResourceGrant::parse("file:///docs/").unwrap();

    // Act + Assert
    assert!(!matches_template(&exact, "file:///docs/a"));
    assert!(matches_template(&exact, "file:///docs/a.md"));
    assert!(matches_template(&prefix, "file:///docs/a"));
}

#[test]
fn template_with_refused_or_unreadable_fixed_prefix_is_dropped() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/").unwrap();

    // Act + Assert
    assert!(!matches_template(&grant, "{uri}"));
    assert!(!matches_template(&grant, "file:///docs/../{name}"));
    assert!(!matches_template(&grant, "file:///docs/%2f{name}"));
    assert!(!matches_template(&grant, "file:///docs/%252e/{name}"));
    assert!(!matches_template(&grant, "file:///docs/%{hex}"));
}
