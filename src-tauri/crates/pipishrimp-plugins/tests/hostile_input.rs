//! Parsers that read third-party text (plugin manifests, the registry index, frontmatter, command
//! templates, key lists, suggestion hints, registry source specs) must never panic, whatever they
//! are fed: truncated, spliced, duplicated or noisy documents derived from valid ones.

use pipishrimp_plugins::manifest::Manifest;

const MANIFESTS: &[&str] = &[
    include_str!("fixtures/docs-skills/plugin.toml"),
    include_str!("fixtures/echo-mcp/plugin.toml"),
    include_str!("fixtures/echo-provider/plugin.toml"),
];

const INDEX: &str = r#"{"schema":1,"updated":"2026-12-01","plugins":[{"name":"docs-skills","description":"d","license":"MIT","homepage":"https://example.test","keywords":["a","b"],"versions":[{"version":"1.0.0","url":"https://example.test/p.tar.gz","sha256":"0000000000000000000000000000000000000000000000000000000000000000","size":10,"provides":{"commands":["hello"]}}]}]}"#;

const FRONTMATTER: &str =
    "---\nname: guide\ndescription: Write docs\n---\nBody text with {{args}} and {{workdir}}.\n";

const KEYS: &str = r#"[{"id":"k1","public_key":"RWQ=","comment":"c"}]"#;

const NOISE: &[&str] = &[
    "\0",
    "\u{feff}",
    "\u{200d}",
    "\u{202e}",
    "é",
    "中",
    "😀",
    "\"",
    "'",
    "\\",
    "[",
    "]",
    "{",
    "}",
    "=",
    ",",
    ":",
    "\n",
    "\r\n",
    "---",
    "{{",
    "}}",
    "{{args}}",
    "0",
    "-1",
    "99999999999999999999",
    "true",
    "null",
];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Nearest char boundary at or below `i`.
fn floor(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn mutate(rng: &mut Rng, seed: &str) -> String {
    let mut s = seed.to_string();
    for _ in 0..1 + rng.below(4) {
        match rng.below(6) {
            0 => {
                let at = floor(&s, rng.below(s.len() + 1));
                s.truncate(at);
            }
            1 => {
                let a = floor(&s, rng.below(s.len() + 1));
                let b = floor(&s, a + rng.below(24));
                s.replace_range(a..b, "");
            }
            2 => {
                let at = floor(&s, rng.below(s.len() + 1));
                s.insert_str(at, NOISE[rng.below(NOISE.len())]);
            }
            3 => {
                let a = floor(&s, rng.below(s.len() + 1));
                let b = floor(&s, a + rng.below(60));
                let chunk = s[a..b].to_string();
                let at = floor(&s, rng.below(s.len() + 1));
                s.insert_str(at, &chunk);
            }
            4 => {
                let at = floor(&s, rng.below(s.len() + 1));
                let big = "x".repeat(1 + rng.below(5000));
                s.insert_str(at, &big);
            }
            _ => {
                let a = floor(&s, rng.below(s.len() + 1));
                let b = floor(&s, a + 1 + rng.below(4));
                s.replace_range(a..b, NOISE[rng.below(NOISE.len())]);
            }
        }
    }
    s
}

#[test]
fn mutated_documents_never_panic_the_parsers() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let mut ok = 0usize;
    for round in 0..3000 {
        let seed = MANIFESTS[round % MANIFESTS.len()];
        let m = mutate(&mut rng, seed);
        ok += usize::from(Manifest::parse(&m).is_ok());
        let _ = pipishrimp_plugins::index::Index::parse(&mutate(&mut rng, INDEX));
        let fm = mutate(&mut rng, FRONTMATTER);
        let _ = pipishrimp_plugins::frontmatter::parse(&fm);
        let _ = pipishrimp_plugins::template::expand_template(&fm, &mutate(&mut rng, "a b"), "/w");
        let _ = pipishrimp_plugins::signature::parse_trusted_keys(&mutate(&mut rng, KEYS));
        let _ = pipishrimp_plugins::suggest::parse_hints(&mutate(
            &mut rng,
            "[hints]\ndocs = \"docs-skills\"\n",
        ));
        let _ = pipishrimp_plugins::fetch::RegistrySource::parse(&mutate(
            &mut rng,
            "https://example.test/index.json",
        ));
    }
    // sanity: the seeds themselves are valid, so the mutations really explore near-valid input
    for m in MANIFESTS {
        assert!(Manifest::parse(m).is_ok());
    }
    if let Err(e) = pipishrimp_plugins::index::Index::parse(INDEX) {
        panic!("index seed must be valid: {e:#}");
    }
    assert!(
        ok > 0,
        "no mutated manifest stayed valid: the fuzzing is too destructive"
    );
}
