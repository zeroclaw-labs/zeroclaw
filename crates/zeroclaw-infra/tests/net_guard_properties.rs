//! Property tests for the network guard in `zeroclaw-infra`.
//!
//! Each property states an invariant that a past SSRF or egress-policy defect
//! broke: a private address reached through an IPv6 embedding, a denied
//! address hidden behind a public one in the same DNS answer, a wildcard that
//! matched more hosts than it reads, and so on.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestCaseError};
use zeroclaw_infra::net_guard::{
    Nat64Prefix, NetworkGuardError, PrivateNetworkAccess, ResolvedDestination, egress_host_matches,
    egress_pattern_contains, host_matches_allowlist, is_cloud_metadata_ip, is_non_global_v4,
    is_non_global_v6, is_private_or_local_host, normalize_domain, normalize_egress_pattern,
    normalize_host, validate_resolved_ips_are_public, validate_resolved_ips_exclude_metadata,
};

/// The bytes of `zeroclaw`.
const SEED: u64 = 0x7A65_726F_636C_6177;

/// Every run checks the same cases unless `PROPTEST_RNG_SEED` names another
/// seed, and a failing case is reported, not written into the source tree.
fn config() -> ProptestConfig {
    let defaults = ProptestConfig::default();
    let rng_seed = match defaults.rng_seed {
        RngSeed::Random => RngSeed::Fixed(SEED),
        chosen => chosen,
    };
    ProptestConfig {
        failure_persistence: None,
        rng_seed,
        ..defaults
    }
}

// ── Generators ──────────────────────────────────────────────────────────

/// Any IPv4 address, weighted toward the special-purpose ranges.
fn any_ipv4() -> impl Strategy<Value = Ipv4Addr> {
    prop_oneof![
        3 => any::<u32>().prop_map(Ipv4Addr::from),
        2 => private_ipv4(),
        1 => metadata_ipv4(),
    ]
}

/// Addresses in ranges that are never globally routable, none of them a
/// metadata address: private, loopback, shared, "this network", multicast,
/// reserved, documentation and benchmarking space.
fn private_ipv4() -> impl Strategy<Value = Ipv4Addr> {
    let tail = || (any::<u8>(), any::<u8>());
    prop_oneof![
        (any::<u8>(), tail()).prop_map(|(b, (c, d))| Ipv4Addr::new(10, b, c, d)),
        (any::<u8>(), tail()).prop_map(|(b, (c, d))| Ipv4Addr::new(127, b, c, d)),
        (16u8..32, tail()).prop_map(|(b, (c, d))| Ipv4Addr::new(172, b, c, d)),
        tail().prop_map(|(c, d)| Ipv4Addr::new(192, 168, c, d)),
        (64u8..100, tail()).prop_map(|(b, (c, d))| Ipv4Addr::new(100, b, c, d)),
        (any::<u8>(), tail()).prop_map(|(b, (c, d))| Ipv4Addr::new(0, b, c, d)),
        (224u8..240, any::<u8>(), tail()).prop_map(|(a, b, (c, d))| Ipv4Addr::new(a, b, c, d)),
        (240u8..=255, any::<u8>(), tail()).prop_map(|(a, b, (c, d))| Ipv4Addr::new(a, b, c, d)),
        (18u8..20, tail()).prop_map(|(b, (c, d))| Ipv4Addr::new(198, b, c, d)),
        (
            prop::sample::select(vec![
                [192, 0, 0],
                [192, 0, 2],
                [198, 51, 100],
                [203, 0, 113]
            ]),
            any::<u8>(),
        )
            .prop_map(|([a, b, c], d)| Ipv4Addr::new(a, b, c, d)),
    ]
}

/// IPv6 addresses that are never globally routable, none of them a metadata
/// address: loopback, unspecified, link-local, unique-local, multicast and
/// documentation space.
fn private_ipv6() -> impl Strategy<Value = Ipv6Addr> {
    let in_block = |block: u16, tail: u128| {
        Ipv6Addr::from((u128::from(block) << 112) | (tail & (u128::MAX >> 16)))
    };
    prop_oneof![
        Just(Ipv6Addr::LOCALHOST),
        Just(Ipv6Addr::UNSPECIFIED),
        any::<u128>().prop_map(move |tail| in_block(0xfe80, tail)),
        any::<u128>().prop_map(move |tail| in_block(0xfc00, tail)),
        any::<u128>().prop_map(move |tail| in_block(0xff02, tail)),
        any::<u128>().prop_map(|tail| {
            Ipv6Addr::from((0x2001_0db8u128 << 96) | (tail & (u128::MAX >> 32)))
        }),
    ]
}

fn metadata_ipv4() -> impl Strategy<Value = Ipv4Addr> {
    prop_oneof![
        2 => (any::<u8>(), any::<u8>()).prop_map(|(c, d)| Ipv4Addr::new(169, 254, c, d)),
        1 => Just(Ipv4Addr::new(100, 100, 100, 200)),
        1 => Just(Ipv4Addr::new(168, 63, 129, 16)),
    ]
}

/// Addresses that are globally routable beyond question.
fn public_ip() -> impl Strategy<Value = IpAddr> {
    prop::sample::select(vec![
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
    ])
}

/// The ways an IPv6 address can carry an IPv4 destination on every network.
#[derive(Clone, Copy, Debug)]
enum Embedding {
    Mapped,
    WellKnownNat64,
    Compatible,
    SixToFour { tail: u128 },
}

impl Embedding {
    fn embed(self, v4: Ipv4Addr) -> Ipv6Addr {
        let [a, b, c, d] = v4.octets();
        let high = u16::from_be_bytes([a, b]);
        let low = u16::from_be_bytes([c, d]);
        match self {
            Self::Mapped => v4.to_ipv6_mapped(),
            Self::WellKnownNat64 => Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, high, low),
            Self::Compatible => Ipv6Addr::new(0, 0, 0, 0, 0, 0, high, low),
            Self::SixToFour { tail } => {
                let prefix = (0x2002u128 << 112) | (u128::from(u32::from(v4)) << 80);
                Ipv6Addr::from(prefix | (tail & (u128::MAX >> 48)))
            }
        }
    }
}

/// Embeddings that reach the embedded IPv4 destination directly.
fn routed_embedding() -> impl Strategy<Value = Embedding> {
    prop::sample::select(vec![Embedding::Mapped, Embedding::WellKnownNat64])
}

fn any_embedding() -> impl Strategy<Value = Embedding> {
    prop_oneof![
        routed_embedding(),
        Just(Embedding::Compatible),
        any::<u128>().prop_map(|tail| Embedding::SixToFour { tail }),
    ]
}

/// An address a public-only destination must never resolve to.
fn denied_ip() -> impl Strategy<Value = IpAddr> {
    prop_oneof![
        3 => private_ipv4().prop_map(IpAddr::V4),
        2 => metadata_ipv4().prop_map(IpAddr::V4),
        2 => (private_ipv4(), routed_embedding())
            .prop_map(|(v4, embedding)| IpAddr::V6(embedding.embed(v4))),
        2 => private_ipv6().prop_map(IpAddr::V6),
        1 => Just(IpAddr::V6(Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254))),
    ]
}

/// A private address that an operator opt-in may reach: not a metadata one.
fn private_non_metadata_ip() -> impl Strategy<Value = IpAddr> {
    prop_oneof![
        3 => private_ipv4().prop_map(IpAddr::V4),
        1 => private_ipv6().prop_map(IpAddr::V6),
    ]
}

fn metadata_ip() -> impl Strategy<Value = IpAddr> {
    prop_oneof![
        2 => metadata_ipv4().prop_map(IpAddr::V4),
        2 => (metadata_ipv4(), any_embedding())
            .prop_map(|(v4, embedding)| IpAddr::V6(embedding.embed(v4))),
        1 => any::<u64>().prop_map(|host| {
            IpAddr::V6(Ipv6Addr::from((0xfd00_0ec2_0000_0000u128 << 64) | u128::from(host)))
        }),
    ]
}

/// Put `extra` into `base` at a generated position, so no property depends
/// on where in a DNS answer the interesting address sits.
fn inserted_at<T: Clone + std::fmt::Debug>(
    base: impl Strategy<Value = Vec<T>>,
    extra: impl Strategy<Value = T>,
) -> impl Strategy<Value = Vec<T>> {
    (base, extra, any::<prop::sample::Index>()).prop_map(|(mut items, extra, position)| {
        let position = position.index(items.len() + 1);
        items.insert(position, extra);
        items
    })
}

fn label() -> impl Strategy<Value = String> {
    "[a-z0-9]([a-z0-9-]{0,6}[a-z0-9])?"
}

/// A lowercase DNS name of two to four labels with an alphabetic last label.
fn domain() -> impl Strategy<Value = String> {
    (prop::collection::vec(label(), 1..4), "[a-z]{2,6}")
        .prop_map(|(labels, top)| format!("{}.{top}", labels.join(".")))
}

fn mixed_case(text: String) -> impl Strategy<Value = String> {
    prop::collection::vec(any::<bool>(), text.len()).prop_map(move |upper| {
        text.chars()
            .zip(upper)
            .map(|(character, upper)| {
                if upper {
                    character.to_ascii_uppercase()
                } else {
                    character
                }
            })
            .collect()
    })
}

// ── Address classes through IPv6 embeddings ─────────────────────────────

proptest! {
    #![proptest_config(config())]

    #[test]
    fn routed_ipv6_embedding_is_classified_as_the_ipv4_it_reaches(
        v4 in any_ipv4(),
        embedding in routed_embedding(),
    ) {
        prop_assert_eq!(is_non_global_v6(embedding.embed(v4)), is_non_global_v4(v4));
    }

    #[test]
    fn metadata_address_is_recognized_through_every_ipv6_embedding(
        v4 in any_ipv4(),
        embedding in any_embedding(),
    ) {
        prop_assert_eq!(
            is_cloud_metadata_ip(IpAddr::V6(embedding.embed(v4))),
            is_cloud_metadata_ip(IpAddr::V4(v4))
        );
    }

    #[test]
    fn private_host_check_ignores_case_brackets_and_root_dot(
        ip in prop_oneof![
            any_ipv4().prop_map(IpAddr::V4),
            (any_ipv4(), any_embedding()).prop_map(|(v4, embedding)| IpAddr::V6(embedding.embed(v4))),
            any::<u128>().prop_map(|bits| IpAddr::V6(Ipv6Addr::from(bits))),
        ],
    ) {
        let expected = match ip {
            IpAddr::V4(v4) => is_non_global_v4(v4),
            IpAddr::V6(v6) => is_non_global_v6(v6),
        };
        let plain = ip.to_string();
        prop_assert_eq!(is_private_or_local_host(&plain), expected);
        prop_assert_eq!(is_private_or_local_host(&plain.to_uppercase()), expected);
        prop_assert_eq!(is_private_or_local_host(&format!("{plain}.")), expected);
        if ip.is_ipv6() {
            prop_assert_eq!(is_private_or_local_host(&format!("[{plain}]")), expected);
        }
    }

    #[test]
    fn local_names_are_private_in_any_spelling(
        name in (prop::collection::vec(label(), 0..3), prop::sample::select(vec!["localhost", "local"]))
            .prop_filter("a bare `local` is an ordinary single label", |(labels, suffix)| {
                !labels.is_empty() || *suffix == "localhost"
            })
            .prop_map(|(mut labels, suffix)| {
                labels.push(suffix.to_string());
                labels.join(".")
            })
            .prop_flat_map(mixed_case),
        root_dot in any::<bool>(),
    ) {
        let host = if root_dot { format!("{name}.") } else { name };
        prop_assert!(is_private_or_local_host(&host), "{host} was treated as public");
    }
}

// ── Validation of a resolved answer set ─────────────────────────────────

proptest! {
    #![proptest_config(config())]

    #[test]
    fn public_only_validation_rejects_a_denied_address_anywhere_in_the_answer(
        ips in inserted_at(prop::collection::vec(public_ip(), 0..4), denied_ip()),
    ) {
        prop_assert!(
            validate_resolved_ips_are_public("example.com", &ips, &[]).is_err(),
            "accepted {ips:?}"
        );
    }
}

// ── Pinned destinations ─────────────────────────────────────────────────

fn socket_addresses(ips: &[IpAddr], port: u16) -> Vec<SocketAddr> {
    ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn destination_pins_the_validated_addresses_in_resolver_order(
        ips in prop::collection::vec(public_ip(), 1..6),
        port in 1u16..,
    ) {
        let addresses = socket_addresses(&ips, port);
        let destination = ResolvedDestination::new(
            "Example.COM.",
            port,
            addresses.clone(),
            PrivateNetworkAccess::Deny,
            &[],
        );
        let mut expected = Vec::new();
        for address in addresses {
            if !expected.contains(&address) {
                expected.push(address);
            }
        }
        let destination = destination.map_err(|error| TestCaseError::fail(error.to_string()))?;
        prop_assert_eq!(destination.host(), "example.com");
        prop_assert_eq!(destination.port(), port);
        prop_assert_eq!(destination.addresses(), expected.as_slice());
    }

    #[test]
    fn destination_refuses_an_answer_that_spans_public_and_private(
        ips in inserted_at(
            inserted_at(
                prop::collection::vec(prop_oneof![public_ip(), private_non_metadata_ip()], 0..3),
                public_ip(),
            ),
            private_non_metadata_ip(),
        ),
        port in 1u16..,
    ) {
        let addresses = socket_addresses(&ips, port);
        let allowed = ResolvedDestination::new(
            "example.com",
            port,
            addresses.clone(),
            PrivateNetworkAccess::Allow,
            &[],
        );
        prop_assert_eq!(allowed, Err(NetworkGuardError::MixedAddressClasses));

        let denied = ResolvedDestination::new(
            "example.com",
            port,
            addresses,
            PrivateNetworkAccess::Deny,
            &[],
        );
        prop_assert!(
            matches!(denied, Err(NetworkGuardError::PrivateNetworkDenied { .. })),
            "got {denied:?}"
        );
    }

    #[test]
    fn destination_refuses_metadata_whatever_the_private_opt_in(
        ips in inserted_at(
            prop::collection::vec(private_non_metadata_ip(), 0..3),
            metadata_ip(),
        ),
        access in prop::sample::select(vec![PrivateNetworkAccess::Allow, PrivateNetworkAccess::Deny]),
        port in 1u16..,
    ) {
        let destination =
            ResolvedDestination::new("example.com", port, socket_addresses(&ips, port), access, &[]);
        prop_assert!(
            matches!(destination, Err(NetworkGuardError::CloudMetadata { .. })),
            "got {destination:?}"
        );
    }

    #[test]
    fn destination_refuses_an_address_on_another_port(
        ips in prop::collection::vec(public_ip(), 1..4),
        port in 1u16..,
        other_port in 1u16..,
        position in any::<prop::sample::Index>(),
    ) {
        prop_assume!(port != other_port);
        let mut addresses = socket_addresses(&ips, port);
        let position = position.index(addresses.len());
        addresses[position].set_port(other_port);
        let destination = ResolvedDestination::new(
            "example.com",
            port,
            addresses,
            PrivateNetworkAccess::Deny,
            &[],
        );
        prop_assert!(
            matches!(destination, Err(NetworkGuardError::PortMismatch { expected, .. }) if expected == port),
            "got {destination:?}"
        );
    }
}

// ── Network-specific NAT64 prefixes ─────────────────────────────────────

/// RFC 6052 section 2.2: for each prefix length, the octets that carry the
/// embedded IPv4 address. Octet 8 is skipped for every length below 96.
const NAT64_LAYOUTS: [(u8, [usize; 4]); 6] = [
    (32, [4, 5, 6, 7]),
    (40, [5, 6, 7, 9]),
    (48, [6, 7, 9, 10]),
    (56, [7, 9, 10, 11]),
    (64, [9, 10, 11, 12]),
    (96, [12, 13, 14, 15]),
];

/// A declared prefix in global unicast space and an address inside it that
/// embeds `embedded`. Every bit outside the prefix and the embedded address,
/// the u-octet included, comes from `filler`.
#[derive(Clone, Debug)]
struct Nat64Case {
    prefix: Nat64Prefix,
    prefix_len: u8,
    address: Ipv6Addr,
    embedded: Ipv4Addr,
}

fn nat64_case(embedded: impl Strategy<Value = Ipv4Addr>) -> impl Strategy<Value = Nat64Case> {
    (
        prop::sample::select(NAT64_LAYOUTS.to_vec()),
        any::<u128>(),
        any::<u128>(),
        embedded,
    )
        .prop_map(|((prefix_len, layout), prefix_bits, filler, embedded)| {
            let prefix_mask = !(u128::MAX >> prefix_len);
            let global_unicast = (0x2a01u128 << 112) | (prefix_bits & (u128::MAX >> 16));
            let network = global_unicast & prefix_mask;

            let mut octets = (network | (filler & !prefix_mask)).to_be_bytes();
            for (position, octet) in layout.into_iter().zip(embedded.octets()) {
                octets[position] = octet;
            }

            let prefix = Nat64Prefix::parse(&format!("{}/{prefix_len}", Ipv6Addr::from(network)))
                .expect("a masked network with an RFC 6052 length is a valid prefix");
            Nat64Case {
                prefix,
                prefix_len,
                address: Ipv6Addr::from(octets),
                embedded,
            }
        })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn nat64_prefix_decodes_the_ipv4_address_it_embeds(case in nat64_case(any_ipv4())) {
        prop_assert_eq!(case.prefix.prefix_len(), case.prefix_len);
        prop_assert_eq!(case.prefix.embedded_ipv4(case.address), Some(case.embedded));
    }

    #[test]
    fn nat64_prefix_ignores_addresses_outside_it(
        case in nat64_case(any_ipv4()),
        flipped_bit in any::<prop::sample::Index>(),
    ) {
        let bit = flipped_bit.index(usize::from(case.prefix_len));
        let outside = u128::from_be_bytes(case.address.octets()) ^ (1u128 << (127 - bit));
        prop_assert_eq!(case.prefix.embedded_ipv4(Ipv6Addr::from(outside)), None);
    }

    #[test]
    fn declared_nat64_prefix_exposes_the_metadata_address_behind_it(
        case in nat64_case(metadata_ipv4()),
    ) {
        let ips = [IpAddr::V6(case.address)];
        prop_assert!(
            validate_resolved_ips_are_public("example.com", &ips, &[case.prefix]).is_err()
        );
        prop_assert!(
            validate_resolved_ips_exclude_metadata("example.com", &ips, &[case.prefix]).is_err()
        );
    }

    #[test]
    fn overlapping_nat64_prefixes_cannot_vouch_for_each_other(
        network in any::<u16>(),
        public in prop::sample::select(vec![
            Ipv4Addr::new(1, 1, 1, 1),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(93, 184, 216, 34),
        ]),
        middle in any::<u32>(),
        denied in prop_oneof![private_ipv4(), metadata_ipv4()],
        narrow_first in any::<bool>(),
    ) {
        // One address inside a /32 and a nested /96: the /32 decodes octets
        // 4..8 to a public address, the /96 decodes octets 12..16 to a denied
        // one. Both translations are declared, so the address is refused.
        let mut octets = [0u8; 16];
        octets[..2].copy_from_slice(&0x2a01u16.to_be_bytes());
        octets[2..4].copy_from_slice(&network.to_be_bytes());
        octets[4..8].copy_from_slice(&public.octets());
        octets[8..12].copy_from_slice(&middle.to_be_bytes());
        octets[12..].copy_from_slice(&denied.octets());
        let address = Ipv6Addr::from(octets);

        let bits = u128::from_be_bytes(octets);
        let wide = Nat64Prefix::parse(&format!("{}/32", Ipv6Addr::from(bits & !(u128::MAX >> 32))))
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
        let narrow = Nat64Prefix::parse(&format!("{}/96", Ipv6Addr::from(bits & !(u128::MAX >> 96))))
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
        prop_assert_eq!(wide.embedded_ipv4(address), Some(public));
        prop_assert_eq!(narrow.embedded_ipv4(address), Some(denied));

        let prefixes = if narrow_first { [narrow, wide] } else { [wide, narrow] };
        prop_assert!(
            validate_resolved_ips_are_public("example.com", &[IpAddr::V6(address)], &prefixes)
                .is_err(),
            "accepted {address} under {prefixes:?}"
        );
    }
}

// ── Request host normalization ──────────────────────────────────────────

/// A request host in one of the spellings a caller may send: a DNS name in
/// any letter case with an optional root dot, an IPv4 literal, or an IPv6
/// literal with or without brackets.
fn request_host() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => (domain().prop_flat_map(mixed_case), any::<bool>())
            .prop_map(|(name, root_dot)| if root_dot { format!("{name}.") } else { name }),
        1 => any_ipv4().prop_map(|v4| v4.to_string()),
        1 => (any::<u128>(), any::<bool>()).prop_map(|(bits, bracketed)| {
            let v6 = Ipv6Addr::from(bits);
            if bracketed { format!("[{v6}]") } else { v6.to_string() }
        }),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn normalized_request_host_is_canonical_and_stable(host in request_host()) {
        let normalized = normalize_host(&host)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
        prop_assert_eq!(normalize_host(&normalized), Ok(normalized.clone()));
        prop_assert_eq!(&normalized, &normalized.to_ascii_lowercase());
        prop_assert!(!normalized.starts_with('[') && !normalized.ends_with(']'));
        prop_assert!(!normalized.ends_with('.'));
    }

    #[test]
    fn request_host_with_url_syntax_is_refused(
        name in domain(),
        intruder in prop::sample::select(vec![
            "/", "@", "?", "#", "\\", ":", " ", "\t", "\n", "\u{0}", "%", "_", "*", ",", "'",
        ]),
        position in any::<prop::sample::Index>(),
        tail in "[a-z0-9]{0,6}",
    ) {
        let position = position.index(name.len() + 1);
        let host = format!("{}{intruder}{tail}{}", &name[..position], &name[position..]);
        prop_assert!(normalize_host(&host).is_err(), "accepted {host:?}");
    }
}

// ── Egress grammar and matching ─────────────────────────────────────────

/// Operator-written egress entries: mostly near-valid, with the mistakes the
/// grammar exists to refuse mixed in.
fn egress_entry() -> impl Strategy<Value = String> {
    let host = prop_oneof![
        4 => domain(),
        1 => label(),
        1 => any_ipv4().prop_map(|v4| v4.to_string()),
        1 => any::<u128>().prop_map(|bits| Ipv6Addr::from(bits).to_string()),
        1 => any::<u128>().prop_map(|bits| format!("[{}]", Ipv6Addr::from(bits))),
    ];
    let decoration = prop::sample::select(vec![
        "", "", "", "", "*.", "*.", "*.*.", "https://", " ", "user@",
    ]);
    let suffix = prop::sample::select(vec![
        "",
        "",
        "",
        "",
        ".",
        ":8443",
        "/path",
        "?q=1",
        "#frag",
        " ",
        ",b.example",
        "'",
    ]);
    (decoration, host.prop_flat_map(mixed_case_sometimes), suffix)
        .prop_map(|(decoration, host, suffix)| format!("{decoration}{host}{suffix}"))
}

fn mixed_case_sometimes(text: String) -> impl Strategy<Value = String> {
    prop_oneof![3 => Just(text.clone()), 1 => mixed_case(text)]
}

fn canonical_egress_pattern() -> impl Strategy<Value = String> {
    (any::<bool>(), small_domain())
        .prop_map(|(wildcard, name)| if wildcard { format!("*.{name}") } else { name })
}

/// Names over a three-letter alphabet, so generated patterns and hosts
/// overlap often enough to exercise matching.
fn small_domain() -> impl Strategy<Value = String> {
    prop::collection::vec(small_label(), 2..5).prop_map(|labels| labels.join("."))
}

fn small_label() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["a", "b", "c"])
}

/// A name related to `base`: the name itself, a subdomain one or two labels
/// down, a look-alike that only ends with it, or an unrelated name. The name
/// itself is the likeliest, so that independent draws often coincide.
fn name_near(base: &str) -> impl Strategy<Value = String> + use<> {
    let (same, below, deeper, lookalike) = (
        base.to_string(),
        base.to_string(),
        base.to_string(),
        base.to_string(),
    );
    prop_oneof![
        3 => Just(same),
        2 => small_label().prop_map(move |label| format!("{label}.{below}")),
        1 => (small_label(), small_label())
            .prop_map(move |(first, second)| format!("{first}.{second}.{deeper}")),
        1 => small_label().prop_map(move |label| format!("{label}{lookalike}")),
        1 => small_domain(),
    ]
}

fn pattern_near(base: &str) -> impl Strategy<Value = String> + use<> {
    (any::<bool>(), name_near(base))
        .prop_map(|(wildcard, name)| if wildcard { format!("*.{name}") } else { name })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn accepted_egress_entry_is_already_canonical(entry in egress_entry()) {
        if let Ok(pattern) = normalize_egress_pattern(&entry) {
            prop_assert_eq!(normalize_egress_pattern(&pattern), Ok(pattern.clone()));
            prop_assert!(
                pattern == entry || format!("[{pattern}]") == entry,
                "{entry:?} was rewritten to {pattern:?}"
            );
            prop_assert!(
                !pattern.chars().any(|character| {
                    character.is_whitespace()
                        || character.is_ascii_uppercase()
                        || matches!(character, '/' | '@' | '?' | '#' | '\\' | ',' | '\'')
                }),
                "accepted {pattern:?}"
            );
            prop_assert!(pattern != "*" && !pattern[1..].contains('*'));
        }
    }

    #[test]
    fn suffix_entry_matches_strict_subdomains_only(
        name in domain(),
        subdomain in prop::collection::vec(label(), 1..3),
        glued in label(),
    ) {
        let suffix = [format!("*.{name}")];
        let exact = [name.clone()];
        let below = format!("{}.{name}", subdomain.join("."));
        let lookalike = format!("{glued}{name}");

        prop_assert!(egress_host_matches(&below, &suffix));
        prop_assert!(egress_host_matches(&below.to_ascii_uppercase(), &suffix));
        prop_assert!(!egress_host_matches(&name, &suffix), "suffix entry matched its apex");
        prop_assert!(!egress_host_matches(&lookalike, &suffix), "{lookalike} matched {suffix:?}");

        prop_assert!(egress_host_matches(&name, &exact));
        prop_assert!(!egress_host_matches(&below, &exact), "exact entry implied a subdomain");
        prop_assert!(!egress_host_matches(&lookalike, &exact));
        prop_assert!(!egress_host_matches(&name, &[]));
    }

    #[test]
    fn ip_literal_host_is_never_matched_by_a_suffix_entry(
        v4 in any_ipv4(),
        kept_octets in 1usize..4,
        extra in prop::collection::vec(canonical_egress_pattern(), 0..3),
        bracketed in any::<bool>(),
    ) {
        // `*.0.0.1` reads as an ordinary suffix entry yet is the tail of
        // 127.0.0.1; an address has no subdomains for it to match.
        let octets = v4.octets().map(|octet| octet.to_string());
        let mut allowed = vec![format!("*.{}", octets[4 - kept_octets..].join("."))];
        allowed.extend(extra.into_iter().filter(|pattern| pattern.starts_with("*.")));

        let mapped = v4.to_ipv6_mapped().to_string();
        let mapped = if bracketed { format!("[{mapped}]") } else { mapped };
        prop_assert!(!egress_host_matches(&v4.to_string(), &allowed), "{v4} matched {allowed:?}");
        prop_assert!(!egress_host_matches(&mapped, &allowed), "{mapped} matched {allowed:?}");
    }

    #[test]
    fn grant_that_contains_a_carveout_matches_every_host_the_carveout_does(
        (grant, carveout, host) in small_domain().prop_flat_map(|base| {
            (pattern_near(&base), pattern_near(&base), name_near(&base))
        }),
    ) {
        prop_assert_eq!(normalize_egress_pattern(&grant), Ok(grant.clone()));
        prop_assert_eq!(normalize_egress_pattern(&carveout), Ok(carveout.clone()));
        prop_assert!(egress_pattern_contains(&grant, &grant));
        if egress_pattern_contains(&grant, &carveout)
            && egress_host_matches(&host, std::slice::from_ref(&carveout))
        {
            prop_assert!(
                egress_host_matches(&host, std::slice::from_ref(&grant)),
                "{grant} contains {carveout} but does not match {host}"
            );
        }
    }
}

// ── Tool-layer allowlists ───────────────────────────────────────────────

proptest! {
    #![proptest_config(config())]

    #[test]
    fn normalized_allowlist_entry_is_stable(
        entry in prop_oneof![
            egress_entry(),
            domain().prop_map(|name| format!("https://{name}/path?query")),
            domain().prop_flat_map(mixed_case).prop_map(|name| format!(".{name}.")),
        ],
    ) {
        if let Some(normalized) = normalize_domain(&entry) {
            prop_assert_eq!(normalize_domain(&normalized), Some(normalized.clone()));
            prop_assert_eq!(&normalized, &normalized.to_lowercase());
            prop_assert!(!normalized.starts_with('.') && !normalized.ends_with('.'));
            prop_assert!(!normalized.contains(['/', '@', '[', ']', ' ']));
        }
    }

    #[test]
    fn allowlist_entry_with_userinfo_is_refused(
        name in domain(),
        user in "[a-z0-9]{1,8}",
        password in prop::option::of("[a-z0-9]{1,8}"),
        scheme in prop::sample::select(vec!["", "https://", "http://"]),
    ) {
        let userinfo = match password {
            Some(password) => format!("{user}:{password}"),
            None => user,
        };
        let entry = format!("{scheme}{userinfo}@{name}");
        prop_assert_eq!(normalize_domain(&entry), None, "accepted {}", entry);
    }

    #[test]
    fn allowlist_domain_matches_itself_and_subdomains_but_no_lookalike(
        name in domain(),
        subdomain in prop::collection::vec(label(), 1..3),
        glued in label(),
        wildcard in any::<bool>(),
    ) {
        let allowed = [if wildcard { format!("*.{name}") } else { name.clone() }];
        let below = format!("{}.{name}", subdomain.join("."));
        let lookalike = format!("{glued}{name}");
        let extended = format!("{name}.{glued}x");

        prop_assert!(host_matches_allowlist(&name, &allowed));
        prop_assert!(host_matches_allowlist(&below, &allowed));
        prop_assert!(host_matches_allowlist(&lookalike, &["*".to_string()]));
        prop_assert!(!host_matches_allowlist(&lookalike, &allowed), "{lookalike} matched {allowed:?}");
        prop_assert!(!host_matches_allowlist(&extended, &allowed), "{extended} matched {allowed:?}");
    }

    #[test]
    fn ip_literal_host_matches_an_allowlist_entry_only_exactly(
        v4 in any_ipv4(),
        kept_octets in 1usize..4,
        other in prop_oneof![domain(), any_ipv4().prop_map(|other| other.to_string())],
        listed in any::<bool>(),
    ) {
        // The dotted tail of an address reads like a parent domain of it.
        let host = v4.to_string();
        let octets = v4.octets().map(|octet| octet.to_string());
        let mut allowed = vec![octets[4 - kept_octets..].join("."), other];
        if listed {
            allowed.push(host.clone());
        }
        prop_assert_eq!(
            host_matches_allowlist(&host, &allowed),
            allowed.contains(&host),
            "{} against {:?}",
            host,
            allowed
        );
    }
}
