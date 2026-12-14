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

// --- Review findings (Hugo, #101) ---

#[test]
fn dot_segments_with_path_parameters_are_refused() {
    // Arrange
    let refused = [
        "file:///docs/..;/secrets",
        "file:///docs/%2e%2e;x/secrets",
        "file:///docs/.;/a.md",
        "file:///docs/%2e;foo=bar/a.md",
        "file:///docs/..%3b/secrets",
        "file:///docs/%2E%2E%3Bx/secrets",
        "file:///docs/..;x",
    ];
    let allowed = ["file:///docs/a;v=1/b.md", "file:///docs/;v=1/b.md"];

    // Act + Assert
    for raw in refused {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::DotSegment),
            "expected DotSegment for {raw}"
        );
    }
    for raw in allowed {
        assert!(
            ResourceUri::parse(raw).is_ok(),
            "expected Ok for non-dot path parameter in {raw}"
        );
    }
}

#[test]
fn empty_path_segments_are_refused() {
    // Arrange
    let refused = [
        "file:///docs//etc/passwd",
        "file:////etc/passwd",
        "file:///docs//",
        "https://example.com//etc/passwd",
        "urn:docs//etc/passwd",
    ];
    let allowed = ["file:///docs/", "file:///", "https://example.com/"];

    // Act + Assert
    for raw in refused {
        let err = ResourceUri::parse(raw).unwrap_err();
        assert_eq!(
            err,
            UriError::EmptySegment,
            "expected EmptySegment for {raw}"
        );
        assert_eq!(err.rule(), "empty_segment");
    }
    assert_eq!(
        ResourceGrant::parse("file:///docs//"),
        Err(UriError::EmptySegment)
    );
    for raw in allowed {
        assert!(
            ResourceUri::parse(raw).is_ok(),
            "expected Ok for valid trailing or root slash in {raw}"
        );
    }
}

#[test]
fn grant_with_slash_in_query_or_fragment_is_exact_not_prefix() {
    // Arrange
    let query_grant = ResourceGrant::parse("x://h/a?p=/").unwrap();
    let frag_grant = ResourceGrant::parse("x://h/a#/").unwrap();

    // Act
    let query_exact = ResourceUri::parse("x://h/a?p=/").unwrap();
    let query_other = ResourceUri::parse("x://h/a?p=/evil").unwrap();
    let frag_exact = ResourceUri::parse("x://h/a#/").unwrap();
    let frag_other = ResourceUri::parse("x://h/a#/evil").unwrap();

    // Assert
    assert!(!query_grant.is_prefix());
    assert!(query_grant.matches(&query_exact));
    assert!(!query_grant.matches(&query_other));
    assert!(!frag_grant.is_prefix());
    assert!(frag_grant.matches(&frag_exact));
    assert!(!frag_grant.matches(&frag_other));
}

#[test]
fn grant_without_authority_never_matches_uri_with_authority() {
    // Arrange
    let grant = ResourceGrant::parse("x:/").unwrap();
    let with_authority = ResourceUri::parse("x://evil/a").unwrap();
    let without_authority = ResourceUri::parse("x:/a").unwrap();

    // Act + Assert
    assert!(grant.is_prefix());
    assert!(!grant.matches(&with_authority));
    assert!(grant.matches(&without_authority));
    assert!(!grant.matches_template("x://evil/{name}"));
    assert!(grant.matches_template("x:/{name}"));
}

#[test]
fn grant_with_empty_authority_and_empty_path_is_refused() {
    // Arrange + Act + Assert
    assert_eq!(ResourceGrant::parse("x://"), Err(UriError::Unreadable));
    assert_eq!(ResourceGrant::parse("x:"), Err(UriError::Unreadable));
}

#[test]
fn control_and_overlong_utf8_percent_encodings_are_refused() {
    // Arrange
    let cases = [
        "file:///docs/..%00/secrets",
        "file:///docs/a%0d%0ab",
        "file:///docs/a%1fb",
        "file:///docs/a%7fb",
        "file:///docs/%c0%ae%c0%ae/secrets",
        "file:///docs/%C0%AFsecrets",
        "file:///docs/%C1%9Csecrets",
        "file:///docs/a.md?q=%00",
        "file:///docs/a.md#%C0%AE",
    ];

    // Act + Assert
    for raw in cases {
        let err = ResourceUri::parse(raw).unwrap_err();
        assert_eq!(
            err,
            UriError::DisallowedEncoding,
            "expected DisallowedEncoding for {raw}"
        );
        assert_eq!(err.rule(), "disallowed_encoding");
    }
}

#[test]
fn dot_segments_with_trailing_encoded_space_are_refused() {
    // Arrange
    let refused = [
        "file:///docs/..%20/secrets",
        "file:///docs/.%20/a.md",
        "file:///docs/%2e%2e%20/secrets",
        "file:///docs/..%20;x/secrets",
    ];

    // Act + Assert
    for raw in refused {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::DotSegment),
            "expected DotSegment for {raw}"
        );
    }
    assert!(ResourceUri::parse("file:///docs/my%20doc.md").is_ok());
    assert_eq!(
        ResourceUri::parse("file:///docs/.. ./secrets"),
        Err(UriError::Unreadable)
    );
}

#[test]
fn templates_with_leading_dot_before_variable_are_conservatively_dropped() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs/").unwrap();

    // Act + Assert
    assert!(!matches_template(&grant, "file:///docs/.{name}"));
    assert!(!matches_template(&grant, "file:///docs/..{x}"));
}

#[test]
fn uppercase_encoded_slash_in_path_is_refused() {
    // Arrange + Act + Assert
    assert_eq!(
        ResourceUri::parse("file:///docs/..%2Fsecrets"),
        Err(UriError::EncodedSlash)
    );
    assert_eq!(
        ResourceUri::parse("file:///docs/a%2Fb"),
        Err(UriError::EncodedSlash)
    );
}

#[test]
fn uppercase_encoded_dot_segment_is_refused() {
    // Arrange + Act + Assert
    assert_eq!(
        ResourceUri::parse("file:///docs/%2E%2E/secrets"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceUri::parse("file:///docs/%2E/a.md"),
        Err(UriError::DotSegment)
    );
}

#[test]
fn prefix_grant_does_not_match_different_host_port_userinfo_or_scheme() {
    // Arrange
    let grant = ResourceGrant::parse("https://alice@docs.example:8443/v1/").unwrap();
    let matching = ResourceUri::parse("https://alice@docs.example:8443/v1/a.md").unwrap();
    let non_matching = [
        "https://alice@evil.example:8443/v1/a.md",
        "https://alice@docs.example:9443/v1/a.md",
        "https://alice@docs.example/v1/a.md",
        "https://bob@docs.example:8443/v1/a.md",
        "https://docs.example:8443/v1/a.md",
        "http://alice@docs.example:8443/v1/a.md",
    ];

    // Act + Assert
    assert!(grant.is_prefix());
    assert!(grant.matches(&matching));
    for raw in non_matching {
        let uri = ResourceUri::parse(raw).unwrap();
        assert!(!grant.matches(&uri), "grant must not match {raw}");
    }
}

#[test]
fn exact_grant_without_trailing_slash_does_not_match_sibling_prefix() {
    // Arrange
    let grant = ResourceGrant::parse("file:///docs").unwrap();
    let exact = ResourceUri::parse("file:///docs").unwrap();
    let sibling = ResourceUri::parse("file:///docs-secret/").unwrap();
    let dir = ResourceUri::parse("file:///docs/").unwrap();
    let child = ResourceUri::parse("file:///docs/a.md").unwrap();

    // Act + Assert
    assert!(!grant.is_prefix());
    assert!(grant.matches(&exact));
    assert!(!grant.matches(&sibling));
    assert!(!grant.matches(&dir));
    assert!(!grant.matches(&child));
}

#[test]
fn no_error_variant_echoes_uri_input() {
    // Arrange
    let cases = [
        ("/canary-secret-xyz", UriError::Unreadable),
        ("file:///canary-secret-xyz/../a", UriError::DotSegment),
        ("file:///canary-secret-xyz//a", UriError::EmptySegment),
        ("file:///canary-secret-xyz/%2fa", UriError::EncodedSlash),
        ("file:///canary-secret-xyz/%2541", UriError::DoubleEncoding),
        (
            "file:///canary-secret-xyz/%00",
            UriError::DisallowedEncoding,
        ),
    ];

    // Act + Assert
    for (raw, expected) in cases {
        let err = ResourceUri::parse(raw).unwrap_err();
        assert_eq!(err, expected, "unexpected variant for {raw}");
        assert!(!err.to_string().contains("canary"));
        assert!(!format!("{err:?}").contains("canary"));
    }
}

// --- ADR 0009 #110 follow-up (dots + %20 path segments; `..` in query/fragment) ---

#[test]
fn path_segments_of_only_dots_and_encoded_spaces_are_refused() {
    // Arrange
    let refused = [
        "file:///docs/.../secrets",
        "file:///docs/...",
        "file:///docs/..../secrets",
        "file:///docs/.%20./secrets",
        "file:///docs/..%20./secrets",
        "file:///docs/%20./secrets",
        "file:///docs/%20..%20/secrets",
        "file:///docs/%2e%20%2e/secrets",
        "file:///docs/...;v=1/b.md",
        "file:///docs/.%20.%3Bx/secrets",
        "file:///docs/..%20.;p=1/secrets",
    ];

    // Act + Assert
    for raw in refused {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::DotSegment),
            "expected DotSegment for {raw}"
        );
    }
    assert_eq!(
        ResourceGrant::parse("file:///docs/.../"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/.%20./"),
        Err(UriError::DotSegment)
    );
}

#[test]
fn path_segments_of_encoded_spaces_without_dots_are_allowed() {
    // Arrange
    let allowed = [
        "file:///docs/%20/a.md",
        "file:///docs/%20%20;v=1/a.md",
        "file:///docs/a%20.md",
    ];

    // Act + Assert
    for raw in allowed {
        assert!(
            ResourceUri::parse(raw).is_ok(),
            "expected Ok for segment with no dots: {raw}"
        );
    }
}

#[test]
fn parent_dot_piece_in_query_or_fragment_is_refused() {
    // Arrange
    let refused = [
        "file:///docs/a.md?p=../secrets",
        "file:///docs/a.md?p=..",
        "file:///docs/a.md?..",
        "file:///docs/a.md?a=1&..&b=2",
        "file:///docs/a.md?a=1;..;b=2",
        "file:///docs/a.md?a=b?../c",
        "file:///docs/a.md?p=%2e%2e/secrets",
        "file:///docs/a.md?p=.%2E",
        "file:///docs/a.md?p=%2E%2e",
        "file:///docs/a.md#../x",
        "file:///docs/a.md#..",
        "file:///docs/a.md#sec=..",
        "file:///docs/a.md#a&..&b",
        "file:///docs/a.md#a;..",
        "file:///docs/a.md#%2e%2e/x",
        "file:///docs/a.md?rel=..#..",
    ];

    // Act + Assert
    for raw in refused {
        assert_eq!(
            ResourceUri::parse(raw),
            Err(UriError::DotSegment),
            "expected DotSegment for {raw}"
        );
    }
    assert_eq!(
        ResourceGrant::parse("file:///docs/a.md?p=../x"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/a.md#.."),
        Err(UriError::DotSegment)
    );
}

#[test]
fn non_parent_dots_in_query_or_fragment_are_allowed() {
    // Arrange
    let allowed = [
        "file:///docs/a.md?q=a..b",
        "file:///docs/a.md#v1..v2",
        "file:///docs/a.md?dir=.",
        "file:///docs/a.md?page=.",
        "file:///docs/a.md#.",
        "file:///docs/a.md?p=.%20",
        "file:///docs/a.md?p=.+",
        "file:///docs/a.md?p=%20%20",
        "file:///docs/a.md?p=+++",
        "file:///docs/a.md?p=file.txt",
        "file:///docs/a.md?p=..foo",
        "file:///docs/a.md?p=foo..",
    ];

    // Act + Assert
    for raw in allowed {
        assert!(
            ResourceUri::parse(raw).is_ok(),
            "expected Ok for non-parent dots in query/fragment: {raw}"
        );
    }
}

// --- Product ruling (14 Dec): query/fragment %3B split & 2+ dots with spaces ---

#[test]
fn query_and_fragment_pieces_of_two_or_more_dots_and_spaces_or_encoded_semicolon_are_refused() {
    // Arrange
    let refused = [
        "file:///docs/a.md?p=..%3Bx/secrets",
        "file:///docs/a.md?p=..%3bx/secrets",
        "file:///docs/a.md?a=1%3B..%3Bb=2",
        "file:///docs/a.md?p=..%20/secrets",
        "file:///docs/a.md?p=..+/secrets",
        "file:///docs/a.md?p=.%20./secrets",
        "file:///docs/a.md?p=.+./secrets",
        "file:///docs/a.md?p=%20..%20/secrets",
        "file:///docs/a.md?p=+..+/secrets",
        "file:///docs/a.md?p=%2e%2e%20/secrets",
        "file:///docs/a.md?p=%2E%2e+/secrets",
        "file:///docs/a.md?q=...",
        "file:///docs/a.md?q=...%20",
        "file:///docs/a.md?q=..%20%3Bx",
        "file:///docs/a.md#...",
        "file:///docs/a.md#..%3Bx",
        "file:///docs/a.md#..%3bx",
        "file:///docs/a.md#..%20",
        "file:///docs/a.md#..+",
        "file:///docs/a.md#.+.",
    ];

    // Act + Assert
    for raw in refused {
        let err = ResourceUri::parse(raw).unwrap_err();
        assert_eq!(err, UriError::DotSegment, "expected DotSegment for {raw}");
        assert_eq!(err.rule(), "dot_segment");
    }
    assert_eq!(
        ResourceGrant::parse("file:///docs/a.md?p=..%3Bx/secrets"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/a.md?p=..%20/secrets"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/a.md?p=..+/secrets"),
        Err(UriError::DotSegment)
    );
    assert_eq!(
        ResourceGrant::parse("file:///docs/a.md#..%20"),
        Err(UriError::DotSegment)
    );
}

#[test]
fn templates_with_fragment_after_query_are_accepted_and_second_hash_is_refused() {
    // Arrange
    use crate::mcp::grants::ResourceMatcher;
    let matcher = UriResourceMatcher;
    let grant = ResourceGrant::parse("https://docs.example.com/").unwrap();
    let valid = [
        "https://docs.example.com/items/{id}?format=md#summary",
        "https://docs.example.com/search?q={term}#results",
        "https://docs.example.com/items/{id}?a={a}&b=1#{sec}",
        "https://docs.example.com/items/{id}#summary",
    ];
    let invalid = [
        "https://docs.example.com/items/{id}?format=md#a#b",
        "https://docs.example.com/items/{id}#a/{other}#b",
        "https://docs.example.com/a#sec{id}#two",
        "https://docs.example.com/items/{id}?p=..%20#summary",
        "https://docs.example.com/items/{id}?format=md#..%3Bx",
    ];

    // Act + Assert
    for tmpl in valid {
        assert!(
            matcher.is_admissible_template(tmpl),
            "expected admissible template: {tmpl}"
        );
        assert!(
            grant.covers_template(tmpl),
            "expected grant to cover template: {tmpl}"
        );
        assert!(
            grant.matches_template(tmpl),
            "expected grant to match template: {tmpl}"
        );
    }
    for tmpl in invalid {
        assert!(
            !matcher.is_admissible_template(tmpl),
            "expected template to be rejected: {tmpl}"
        );
        assert!(
            !grant.covers_template(tmpl),
            "expected grant not to cover invalid template: {tmpl}"
        );
    }
}
