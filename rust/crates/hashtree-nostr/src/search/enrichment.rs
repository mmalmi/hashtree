//! Deterministic Nostr post-search enrichment: diacritic folding, English irregular
//! lemmatizer/stemmer, 25-topic classifier, and enriched `SearchDocument` builder.
//!
//! Mirrors `@hashtree/nostr`'s `postSearchTextEnrichment.ts` and `postSearchEnrichedDocument.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use hashtree_index::routed::SearchDocument;
use regex::Regex;
use serde::Serialize;
use unicode_normalization::UnicodeNormalization;

use crate::StoredNostrEvent;

use super::POST_SEARCH_DOCUMENT_FORMAT;

pub const POST_SEARCH_TOPICS: &[&str] = &[
    "bitcoin",
    "lightning",
    "nostr",
    "programming",
    "ai",
    "privacy",
    "security",
    "opensource",
    "hardware",
    "photography",
    "art",
    "music",
    "video",
    "gaming",
    "science",
    "economics",
    "politics",
    "news",
    "food",
    "travel",
    "sports",
    "health",
    "books",
    "marketplace",
    "memes",
];

fn word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[\p{L}\p{N}][\p{L}\p{N}\p{M}]*(?:['’][\p{L}\p{N}\p{M}]+)*")
            .expect("valid word regex")
    })
}

fn hashtag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|\s)#([\p{L}\p{N}\p{M}_-]+)").expect("valid hashtag regex"))
}

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)https?://[^\s)>'\x22]+").expect("valid url regex"))
}

fn nostr_ref_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:nostr:)?(?:npub|nprofile|note|nevent|naddr)1[a-z0-9]+")
            .expect("valid nostr ref regex")
    })
}

fn is_combining_mark(c: char) -> bool {
    let u = c as u32;
    (0x0300..=0x036F).contains(&u)
        || (0x1AB0..=0x1AFF).contains(&u)
        || (0x1DC0..=0x1DFF).contains(&u)
        || (0x20D0..=0x20FF).contains(&u)
        || (0xFE20..=0xFE2F).contains(&u)
}

pub fn fold_diacritics(input: &str) -> String {
    if input.is_ascii() {
        return input.to_ascii_lowercase();
    }
    input
        .nfkd()
        .filter(|&c| !is_combining_mark(c))
        .nfkc()
        .collect::<String>()
        .to_lowercase()
}

fn stop_words() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "a", "about", "after", "all", "also", "am", "an", "and", "any", "are", "as", "at",
            "be", "because", "been", "before", "being", "between", "both", "but", "by", "can",
            "could", "did", "do", "does", "doing", "done", "down", "during", "each", "even", "few",
            "for", "from", "further", "get", "got", "had", "has", "have", "having", "he", "her",
            "here", "hers", "him", "his", "how", "if", "in", "into", "is", "it", "its", "just",
            "like", "may", "me", "more", "most", "my", "no", "nor", "not", "now", "of", "off",
            "on", "once", "one", "only", "or", "other", "our", "out", "over", "own", "same", "she",
            "should", "so", "some", "such", "than", "that", "the", "their", "them", "then",
            "there", "these", "they", "this", "those", "through", "to", "too", "under", "until",
            "up", "very", "was", "we", "were", "what", "when", "where", "which", "while", "who",
            "whom", "why", "will", "with", "would", "you", "your", "yours",
        ]
        .into_iter()
        .collect()
    })
}

fn irregular_lemmas() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        [
            ("ate", "eat"),
            ("eaten", "eat"),
            ("eating", "eat"),
            ("began", "begin"),
            ("begun", "begin"),
            ("beginning", "begin"),
            ("better", "good"),
            ("best", "good"),
            ("blew", "blow"),
            ("blown", "blow"),
            ("bought", "buy"),
            ("buying", "buy"),
            ("broke", "break"),
            ("broken", "break"),
            ("breaking", "break"),
            ("brought", "bring"),
            ("bringing", "bring"),
            ("built", "build"),
            ("building", "build"),
            ("buildings", "build"),
            ("caught", "catch"),
            ("catching", "catch"),
            ("children", "child"),
            ("chose", "choose"),
            ("chosen", "choose"),
            ("choosing", "choose"),
            ("came", "come"),
            ("coming", "come"),
            ("dealt", "deal"),
            ("dealing", "deal"),
            ("did", "do"),
            ("done", "do"),
            ("doing", "do"),
            ("drank", "drink"),
            ("drunk", "drink"),
            ("drinking", "drink"),
            ("drew", "draw"),
            ("drawn", "draw"),
            ("drawing", "draw"),
            ("drove", "drive"),
            ("driven", "drive"),
            ("driving", "drive"),
            ("fell", "fall"),
            ("fallen", "fall"),
            ("falling", "fall"),
            ("fed", "feed"),
            ("feeding", "feed"),
            ("felt", "feel"),
            ("feeling", "feel"),
            ("feelings", "feel"),
            ("feet", "foot"),
            ("fought", "fight"),
            ("fighting", "fight"),
            ("found", "find"),
            ("finding", "find"),
            ("findings", "find"),
            ("flew", "fly"),
            ("flown", "fly"),
            ("flying", "fly"),
            ("forgot", "forget"),
            ("forgotten", "forget"),
            ("froze", "freeze"),
            ("frozen", "freeze"),
            ("freezing", "freeze"),
            ("gave", "give"),
            ("given", "give"),
            ("giving", "give"),
            ("gone", "go"),
            ("going", "go"),
            ("went", "go"),
            ("grew", "grow"),
            ("grown", "grow"),
            ("growing", "grow"),
            ("heard", "hear"),
            ("hearing", "hear"),
            ("held", "hold"),
            ("holding", "hold"),
            ("hid", "hide"),
            ("hidden", "hide"),
            ("hiding", "hide"),
            ("kept", "keep"),
            ("keeping", "keep"),
            ("knew", "know"),
            ("known", "know"),
            ("knowing", "know"),
            ("led", "lead"),
            ("leading", "lead"),
            ("left", "leave"),
            ("leaving", "leave"),
            ("lent", "lend"),
            ("lending", "lend"),
            ("lit", "light"),
            ("lighting", "light"),
            ("lost", "lose"),
            ("losing", "lose"),
            ("made", "make"),
            ("making", "make"),
            ("meant", "mean"),
            ("meaning", "mean"),
            ("men", "man"),
            ("met", "meet"),
            ("meeting", "meet"),
            ("meetings", "meet"),
            ("mice", "mouse"),
            ("paid", "pay"),
            ("paying", "pay"),
            ("payments", "pay"),
            ("payment", "pay"),
            ("people", "person"),
            ("ran", "run"),
            ("running", "run"),
            ("runner", "run"),
            ("runners", "run"),
            ("ridden", "ride"),
            ("rode", "ride"),
            ("riding", "ride"),
            ("risen", "rise"),
            ("rose", "rise"),
            ("rising", "rise"),
            ("said", "say"),
            ("saying", "say"),
            ("sang", "sing"),
            ("sung", "sing"),
            ("singing", "sing"),
            ("sank", "sink"),
            ("sunk", "sink"),
            ("sinking", "sink"),
            ("sat", "sit"),
            ("sitting", "sit"),
            ("saw", "see"),
            ("seen", "see"),
            ("seeing", "see"),
            ("sent", "send"),
            ("sending", "send"),
            ("shook", "shake"),
            ("shaken", "shake"),
            ("shone", "shine"),
            ("shining", "shine"),
            ("shot", "shoot"),
            ("shooting", "shoot"),
            ("shown", "show"),
            ("showed", "show"),
            ("showing", "show"),
            ("slept", "sleep"),
            ("sleeping", "sleep"),
            ("sold", "sell"),
            ("selling", "sell"),
            ("spent", "spend"),
            ("spending", "spend"),
            ("spoke", "speak"),
            ("spoken", "speak"),
            ("speaking", "speak"),
            ("stood", "stand"),
            ("standing", "stand"),
            ("stole", "steal"),
            ("stolen", "steal"),
            ("stealing", "steal"),
            ("stuck", "stick"),
            ("sticking", "stick"),
            ("struck", "strike"),
            ("striking", "strike"),
            ("swam", "swim"),
            ("swum", "swim"),
            ("swimming", "swim"),
            ("taught", "teach"),
            ("teaching", "teach"),
            ("teeth", "tooth"),
            ("thought", "think"),
            ("thinking", "think"),
            ("threw", "throw"),
            ("thrown", "throw"),
            ("throwing", "throw"),
            ("told", "tell"),
            ("telling", "tell"),
            ("took", "take"),
            ("taken", "take"),
            ("taking", "take"),
            ("understood", "understand"),
            ("understanding", "understand"),
            ("woke", "wake"),
            ("woken", "wake"),
            ("waking", "wake"),
            ("women", "woman"),
            ("won", "win"),
            ("winning", "win"),
            ("winner", "win"),
            ("winners", "win"),
            ("wore", "wear"),
            ("worn", "wear"),
            ("wearing", "wear"),
            ("worse", "bad"),
            ("worst", "bad"),
            ("wrote", "write"),
            ("written", "write"),
            ("writing", "write"),
            ("writer", "write"),
            ("writers", "write"),
            ("bitcoins", "bitcoin"),
            ("btc", "bitcoin"),
            ("satoshis", "satoshi"),
            ("sats", "satoshi"),
            ("zaps", "zap"),
            ("zapped", "zap"),
            ("zapping", "zap"),
            ("zapper", "zap"),
            ("nostriches", "nostrich"),
            ("relays", "relay"),
            ("relaying", "relay"),
            ("relayed", "relay"),
            ("wallets", "wallet"),
            ("npubs", "npub"),
            ("nsecs", "nsec"),
            ("cryptocurrencies", "cryptocurr"),
            ("cryptocurrency", "cryptocurr"),
            ("decentralized", "decentr"),
            ("decentralize", "decentr"),
            ("decentralizing", "decentr"),
            ("decentralization", "decentr"),
            ("censorship", "censor"),
            ("censored", "censor"),
            ("censoring", "censor"),
            ("encryption", "encrypt"),
            ("encrypted", "encrypt"),
            ("encrypting", "encrypt"),
            ("authentication", "authent"),
            ("authenticated", "authent"),
            ("authenticating", "authent"),
            ("verification", "verifi"),
            ("verified", "verifi"),
            ("verifying", "verifi"),
            ("synchronization", "sync"),
            ("synchronized", "sync"),
            ("syncing", "sync"),
            ("synced", "sync"),
            ("programming", "program"),
            ("programmed", "program"),
            ("programmer", "program"),
            ("programmers", "program"),
            ("developers", "develop"),
            ("developer", "develop"),
            ("developing", "develop"),
            ("developed", "develop"),
            ("development", "develop"),
            ("photographs", "photograph"),
            ("photography", "photograph"),
            ("photographer", "photograph"),
            ("photographers", "photograph"),
            ("photos", "photo"),
            ("videos", "video"),
            ("articles", "articl"),
            ("podcasts", "podcast"),
            ("communities", "commun"),
            ("community", "commun"),
        ]
        .into_iter()
        .collect()
    })
}

const SUFFIX_STEP_1: &[(&str, &str)] = &[
    ("ational", "ate"),
    ("tional", "tion"),
    ("ization", "ize"),
    ("isation", "ize"),
    ("fulness", "ful"),
    ("ousness", "ous"),
    ("iveness", "ive"),
    ("biliti", "ble"),
    ("bility", "ble"),
    ("logies", "log"),
    ("logy", "log"),
    ("encies", "enc"),
    ("ancies", "anc"),
    ("ments", ""),
    ("ment", ""),
    ("nesses", ""),
    ("ness", ""),
    ("ities", ""),
    ("ity", ""),
    ("ations", ""),
    ("ation", ""),
    ("ators", ""),
    ("ator", ""),
    ("ables", ""),
    ("able", ""),
    ("ibles", ""),
    ("ible", ""),
    ("isms", ""),
    ("ism", ""),
    ("ists", ""),
    ("ist", ""),
    ("ings", ""),
    ("ing", ""),
    ("ies", "y"),
    ("ied", "y"),
    ("sses", "ss"),
    ("ches", "ch"),
    ("shes", "sh"),
    ("xes", "x"),
    ("zes", "z"),
    ("ers", ""),
    ("est", ""),
    ("ful", ""),
    ("less", ""),
    ("ous", ""),
    ("ive", ""),
    ("ize", ""),
    ("ise", ""),
    ("ly", ""),
    ("ed", ""),
    ("er", ""),
    ("es", ""),
];

fn has_vowel(s: &str) -> bool {
    s.bytes()
        .any(|b| matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y'))
}

fn ends_with_double_consonant(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    let last = bytes[bytes.len() - 1];
    let prev = bytes[bytes.len() - 2];
    last == prev
        && matches!(
            last,
            b'b' | b'c'
                | b'd'
                | b'f'
                | b'g'
                | b'h'
                | b'j'
                | b'k'
                | b'l'
                | b'm'
                | b'n'
                | b'p'
                | b'q'
                | b'r'
                | b's'
                | b't'
                | b'v'
                | b'w'
                | b'x'
                | b'z'
        )
}

pub fn stem_and_lemmatize_token(raw: &str) -> String {
    let folded = fold_diacritics(raw);
    let stripped = folded
        .strip_suffix("'s")
        .or_else(|| folded.strip_suffix("’s"))
        .unwrap_or(&folded)
        .trim_start_matches('#')
        .trim();
    if stripped.len() < 3 || stripped.bytes().all(|b| b.is_ascii_digit()) {
        return stripped.to_owned();
    }
    let lemmas = irregular_lemmas();
    if let Some(&lemma) = lemmas.get(stripped) {
        return lemma.to_owned();
    }
    if !stripped.bytes().all(|b| b.is_ascii_lowercase()) {
        return stripped.to_owned();
    }
    let mut word = stripped.to_owned();
    if word.len() > 4
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
    {
        if let Some(&lemma) = lemmas.get(&word[..word.len() - 1]) {
            return lemma.to_owned();
        }
    }
    for &(suffix, replacement) in SUFFIX_STEP_1 {
        if let Some(base) = word.strip_suffix(suffix) {
            if base.len() >= 3 && has_vowel(base) {
                let mut next = String::with_capacity(base.len() + replacement.len());
                next.push_str(base);
                next.push_str(replacement);
                if ends_with_double_consonant(&next)
                    && !matches!(next.as_bytes().last(), Some(b'l' | b's' | b'z'))
                    && next.len() > 3
                {
                    next.pop();
                }
                word = next;
                break;
            }
        }
    }
    if word.len() > 3
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
    {
        word.pop();
    }
    if word.len() > 4 && word.ends_with('e') {
        let prev = word.as_bytes()[word.len() - 2];
        if !matches!(prev, b'a' | b'e' | b'i' | b'o' | b'u' | b'y') {
            word.pop();
        }
    }
    if let Some(&lemma) = lemmas.get(word.as_str()) {
        return lemma.to_owned();
    }
    word
}

pub fn extract_stem_tokens(texts: &[&str], limit: usize) -> Vec<String> {
    let re = word_regex();
    let stops = stop_words();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for &raw in texts {
        if raw.is_empty() {
            continue;
        }
        let normalized = if raw.is_ascii() {
            raw.to_ascii_lowercase()
        } else {
            raw.nfkc()
                .collect::<String>()
                .to_lowercase()
                .replace('’', "'")
        };
        for m in re.find_iter(&normalized) {
            if out.len() >= limit {
                return out;
            }
            let surface = m.as_str();
            if surface.chars().count() < 3 || stops.contains(surface) {
                continue;
            }
            let stem = stem_and_lemmatize_token(surface);
            if stem.chars().count() >= 3
                && stem != surface
                && !stops.contains(stem.as_str())
                && seen.insert(stem.clone())
            {
                out.push(stem);
            }
        }
    }
    out
}

struct TopicRule {
    topic: &'static str,
    strong: HashSet<&'static str>,
    support: HashSet<&'static str>,
    domains: &'static [&'static str],
    kinds: &'static [u32],
}

fn topic_rules() -> &'static Vec<TopicRule> {
    static RULES: OnceLock<Vec<TopicRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let rule = |topic: &'static str,
                    strong: &[&'static str],
                    support: &[&'static str],
                    domains: &'static [&'static str],
                    kinds: &'static [u32]| TopicRule {
            topic,
            strong: strong.iter().copied().collect(),
            support: support.iter().copied().collect(),
            domains,
            kinds,
        };
        vec![
            rule(
                "bitcoin",
                &[
                    "bitcoin",
                    "btc",
                    "satoshi",
                    "sats",
                    "hodl",
                    "mempool",
                    "halving",
                    "utxo",
                    "taproot",
                    "multisig",
                    "selfcustody",
                    "coldcard",
                    "sparrowwallet",
                    "bitcoiner",
                    "bitcoiners",
                    "stackingsats",
                    "soundmoney",
                    "hyperbitcoinization",
                ],
                &[
                    "mining",
                    "miner",
                    "hashrate",
                    "blockchain",
                    "node",
                    "seed",
                    "wallet",
                    "coin",
                    "block",
                    "fee",
                    "fees",
                    "ledger",
                    "custody",
                    "fiat",
                    "proof",
                ],
                &[
                    "mempool.space",
                    "bitcoinmagazine.com",
                    "stacker.news",
                    "bitcoiner.guide",
                ],
                &[],
            ),
            rule(
                "lightning",
                &[
                    "lightning",
                    "lnurl",
                    "bolt11",
                    "bolt12",
                    "cashu",
                    "ecash",
                    "fedimint",
                    "zapathon",
                    "alby",
                    "phoenixwallet",
                    "zeusln",
                    "lnd",
                    "corelightning",
                    "cln",
                    "eclair",
                ],
                &[
                    "zap",
                    "zaps",
                    "zapped",
                    "zapping",
                    "invoice",
                    "channel",
                    "channels",
                    "liquidity",
                    "mint",
                    "mints",
                    "routing",
                    "sats",
                    "payment",
                ],
                &["getalby.com", "amboss.space", "1ml.com", "cashu.space"],
                &[],
            ),
            rule(
                "nostr",
                &[
                    "nostr",
                    "nostrich",
                    "nostriches",
                    "hashtree",
                    "blossom",
                    "damus",
                    "amethyst",
                    "coracle",
                    "yakihonne",
                    "snort",
                    "primal",
                    "iris",
                    "nip05",
                    "nip07",
                    "nip19",
                    "nip46",
                    "nip50",
                    "nip57",
                    "nip65",
                    "nostrdev",
                    "asknostr",
                    "grownostr",
                ],
                &[
                    "relay",
                    "relays",
                    "npub",
                    "nsec",
                    "nevent",
                    "naddr",
                    "zaps",
                    "wot",
                    "pubkey",
                    "client",
                    "decentralized",
                    "protocol",
                    "signer",
                ],
                &[
                    "njump.me",
                    "nostr.com",
                    "nostr.band",
                    "iris.to",
                    "primal.net",
                    "coracle.social",
                    "yakihonne.com",
                ],
                &[],
            ),
            rule(
                "programming",
                &[
                    "rustlang",
                    "typescript",
                    "javascript",
                    "python",
                    "golang",
                    "solidity",
                    "ziglang",
                    "webassembly",
                    "wasm",
                    "kubernetes",
                    "devops",
                    "svelte",
                    "sveltekit",
                    "reactjs",
                    "nextjs",
                    "postgresql",
                    "sqlite",
                    "lmdb",
                    "neovim",
                    "programming",
                    "coding",
                    "softwareengineering",
                ],
                &[
                    "rust",
                    "code",
                    "compiler",
                    "debug",
                    "debugging",
                    "refactor",
                    "algorithm",
                    "database",
                    "linux",
                    "git",
                    "github",
                    "commit",
                    "branch",
                    "api",
                    "sdk",
                    "docker",
                    "server",
                    "backend",
                    "frontend",
                    "cli",
                    "kernel",
                    "library",
                    "crate",
                    "npm",
                    "cargo",
                    "developer",
                    "dev",
                    "software",
                    "bug",
                ],
                &[
                    "github.com",
                    "gitlab.com",
                    "crates.io",
                    "npmjs.com",
                    "stackoverflow.com",
                    "docs.rs",
                ],
                &[],
            ),
            rule(
                "ai",
                &[
                    "llm",
                    "llms",
                    "chatgpt",
                    "openai",
                    "anthropic",
                    "claude",
                    "deepseek",
                    "mistral",
                    "llama3",
                    "qwen",
                    "onnx",
                    "huggingface",
                    "stablediffusion",
                    "midjourney",
                    "neuralnetwork",
                    "machinelearning",
                    "deeplearning",
                    "artificialintelligence",
                    "openweights",
                ],
                &[
                    "ai",
                    "model",
                    "models",
                    "transformer",
                    "inference",
                    "weights",
                    "prompt",
                    "prompts",
                    "agent",
                    "agents",
                    "embedding",
                    "embeddings",
                    "training",
                    "finetune",
                    "gpu",
                    "cuda",
                    "benchmark",
                    "token",
                    "tokens",
                    "neural",
                    "gemini",
                ],
                &["huggingface.co", "openai.com", "anthropic.com"],
                &[],
            ),
            rule(
                "privacy",
                &[
                    "privacy",
                    "cypherpunk",
                    "cypherpunks",
                    "e2ee",
                    "grapheneos",
                    "monero",
                    "xmr",
                    "zcash",
                    "wireguard",
                    "mullvad",
                    "torproject",
                    "tailsos",
                    "selfhosted",
                    "selfhosting",
                    "surveillance",
                    "degoogle",
                ],
                &[
                    "encrypted",
                    "encryption",
                    "pgp",
                    "gpg",
                    "tor",
                    "onion",
                    "vpn",
                    "anonymous",
                    "anonymity",
                    "censorship",
                    "tracking",
                    "metadata",
                    "private",
                    "sovereignty",
                    "freedom",
                    "signal",
                ],
                &[],
                &[],
            ),
            rule(
                "security",
                &[
                    "infosec",
                    "cybersecurity",
                    "opsec",
                    "appsec",
                    "zeroday",
                    "malware",
                    "ransomware",
                    "phishing",
                    "yubikey",
                    "secp256k1",
                    "schnorr",
                    "cryptography",
                ],
                &[
                    "security",
                    "vulnerability",
                    "cve",
                    "exploit",
                    "audit",
                    "firewall",
                    "patch",
                    "breach",
                    "attack",
                    "sha256",
                    "tls",
                    "ssh",
                    "signature",
                    "signatures",
                    "key",
                    "keys",
                    "password",
                    "passkey",
                ],
                &[],
                &[],
            ),
            rule(
                "opensource",
                &[
                    "opensource",
                    "foss",
                    "floss",
                    "freesoftware",
                    "copyleft",
                    "agpl",
                    "gplv3",
                    "decentralized",
                    "p2p",
                    "fediverse",
                ],
                &[
                    "open",
                    "source",
                    "license",
                    "mit",
                    "apache",
                    "gpl",
                    "community",
                    "contributor",
                    "contributors",
                    "fork",
                    "protocol",
                    "federated",
                    "peer",
                    "permissionless",
                ],
                &[],
                &[],
            ),
            rule(
                "hardware",
                &[
                    "raspberrypi",
                    "riscv",
                    "esp32",
                    "arduino",
                    "fpga",
                    "homelab",
                    "3dprinting",
                    "3dprint",
                    "meshtastic",
                    "hamradio",
                    "offgrid",
                ],
                &[
                    "hardware",
                    "pcb",
                    "circuit",
                    "chip",
                    "semiconductor",
                    "cpu",
                    "gpu",
                    "nvme",
                    "raid",
                    "nas",
                    "solar",
                    "battery",
                    "inverter",
                    "antenna",
                    "lora",
                    "radio",
                    "solder",
                    "sensor",
                    "router",
                    "server",
                ],
                &[],
                &[],
            ),
            rule(
                "photography",
                &[
                    "photography",
                    "photostr",
                    "streetphotography",
                    "blackandwhite",
                    "monochrome",
                    "filmphotography",
                    "analogphotography",
                    "leica",
                    "fujifilm",
                    "aperture",
                    "bokeh",
                    "landscape",
                    "astrophotography",
                ],
                &[
                    "photo", "photos", "camera", "lens", "sony", "nikon", "canon", "shutter",
                    "iso", "sunset", "sunrise", "portrait", "shot", "raw", "exposure", "tripod",
                ],
                &[],
                &[20],
            ),
            rule(
                "art",
                &[
                    "artstr",
                    "artwork",
                    "digitalart",
                    "pixelart",
                    "generativeart",
                    "illustration",
                    "watercolor",
                    "oilpainting",
                    "sculpture",
                    "typography",
                    "graphicdesign",
                ],
                &[
                    "art",
                    "artist",
                    "painting",
                    "drawing",
                    "sketch",
                    "canvas",
                    "gallery",
                    "creative",
                    "design",
                    "aesthetic",
                    "illustration",
                    "ink",
                    "brush",
                    "poster",
                ],
                &[],
                &[],
            ),
            rule(
                "music",
                &[
                    "musicstr",
                    "tunestr",
                    "wavlake",
                    "synthesizer",
                    "podcasting",
                    "v4v",
                    "audiophile",
                    "hiphop",
                    "techno",
                    "ambient",
                    "soundtrack",
                ],
                &[
                    "music", "song", "songs", "album", "track", "guitar", "piano", "synth",
                    "beats", "jazz", "rock", "metal", "concert", "vinyl", "playlist", "podcast",
                    "band", "vocals", "producer", "melody",
                ],
                &[
                    "wavlake.com",
                    "spotify.com",
                    "soundcloud.com",
                    "bandcamp.com",
                    "fountain.fm",
                ],
                &[],
            ),
            rule(
                "video",
                &[
                    "livestream",
                    "zapstream",
                    "documentary",
                    "filmmaking",
                    "cinematography",
                    "vlog",
                ],
                &[
                    "video",
                    "videos",
                    "film",
                    "movie",
                    "cinema",
                    "youtube",
                    "stream",
                    "streaming",
                    "animation",
                    "trailer",
                    "episode",
                    "watch",
                    "clip",
                ],
                &[
                    "youtube.com",
                    "youtu.be",
                    "zap.stream",
                    "vimeo.com",
                    "rumble.com",
                ],
                &[21, 22],
            ),
            rule(
                "gaming",
                &[
                    "gaming",
                    "videogames",
                    "indiegame",
                    "indiegames",
                    "retrogaming",
                    "esports",
                    "speedrun",
                    "playstation",
                    "nintendo",
                    "xbox",
                    "minecraft",
                    "boardgames",
                ],
                &[
                    "game",
                    "games",
                    "gamer",
                    "steam",
                    "rpg",
                    "fps",
                    "chess",
                    "doom",
                    "console",
                    "controller",
                    "multiplayer",
                    "quest",
                    "level",
                ],
                &[],
                &[],
            ),
            rule(
                "science",
                &[
                    "astronomy",
                    "astrophysics",
                    "neuroscience",
                    "biotech",
                    "genetics",
                    "quantum",
                    "spacex",
                    "nasa",
                    "mathematics",
                    "physics",
                    "biology",
                    "chemistry",
                ],
                &[
                    "science",
                    "scientific",
                    "research",
                    "paper",
                    "study",
                    "experiment",
                    "space",
                    "rocket",
                    "orbit",
                    "mars",
                    "fusion",
                    "telescope",
                    "universe",
                    "math",
                    "theory",
                    "molecule",
                    "climate",
                ],
                &["arxiv.org", "nature.com", "science.org", "nasa.gov"],
                &[],
            ),
            rule(
                "economics",
                &[
                    "macroeconomics",
                    "austrianeconomics",
                    "federalreserve",
                    "centralbank",
                    "inflation",
                    "hyperinflation",
                    "stagflation",
                    "recession",
                    "treasuries",
                ],
                &[
                    "economics",
                    "economy",
                    "macro",
                    "fed",
                    "fiat",
                    "gold",
                    "silver",
                    "bonds",
                    "equities",
                    "stocks",
                    "tariff",
                    "tariffs",
                    "gdp",
                    "market",
                    "markets",
                    "finance",
                    "investing",
                    "trading",
                    "debt",
                    "interest",
                    "rates",
                ],
                &[],
                &[],
            ),
            rule(
                "politics",
                &[
                    "geopolitics",
                    "libertarian",
                    "libertarianism",
                    "constitution",
                    "freespeech",
                    "censorship",
                    "sovereignty",
                    "elections",
                ],
                &[
                    "politics",
                    "political",
                    "election",
                    "government",
                    "freedom",
                    "liberty",
                    "regulation",
                    "policy",
                    "democracy",
                    "war",
                    "peace",
                    "law",
                    "congress",
                    "senate",
                    "parliament",
                    "president",
                    "vote",
                    "tax",
                    "taxes",
                ],
                &[],
                &[],
            ),
            rule(
                "news",
                &["breakingnews", "journalism", "investigative"],
                &[
                    "news",
                    "breaking",
                    "report",
                    "headline",
                    "headlines",
                    "press",
                    "media",
                    "journalist",
                    "dispatch",
                    "coverage",
                    "announced",
                    "statement",
                ],
                &[],
                &[],
            ),
            rule(
                "food",
                &[
                    "foodstr",
                    "coffeestr",
                    "espresso",
                    "sourdough",
                    "carnivore",
                    "bbq",
                    "ramen",
                    "sushi",
                    "barista",
                    "gastronomy",
                ],
                &[
                    "food",
                    "recipe",
                    "cooking",
                    "cook",
                    "coffee",
                    "steak",
                    "beef",
                    "bread",
                    "pizza",
                    "pasta",
                    "wine",
                    "beer",
                    "restaurant",
                    "kitchen",
                    "chef",
                    "breakfast",
                    "lunch",
                    "dinner",
                    "bake",
                    "baking",
                    "meal",
                ],
                &[],
                &[],
            ),
            rule(
                "travel",
                &[
                    "travelstr",
                    "backpacking",
                    "roadtrip",
                    "digitalnomad",
                    "wanderlust",
                    "mountaineering",
                ],
                &[
                    "travel",
                    "flight",
                    "airport",
                    "hotel",
                    "hiking",
                    "hike",
                    "mountain",
                    "mountains",
                    "beach",
                    "camping",
                    "nomad",
                    "passport",
                    "train",
                    "city",
                    "nature",
                    "outdoors",
                    "adventure",
                    "trip",
                    "island",
                ],
                &[],
                &[],
            ),
            rule(
                "sports",
                &[
                    "marathon",
                    "triathlon",
                    "weightlifting",
                    "powerlifting",
                    "crossfit",
                    "snowboarding",
                    "jiujitsu",
                    "bjj",
                    "ufc",
                    "mma",
                ],
                &[
                    "sports",
                    "sport",
                    "running",
                    "cycling",
                    "bike",
                    "gym",
                    "workout",
                    "fitness",
                    "football",
                    "soccer",
                    "basketball",
                    "tennis",
                    "golf",
                    "swimming",
                    "boxing",
                    "surfing",
                    "skiing",
                    "climbing",
                    "trail",
                ],
                &[],
                &[],
            ),
            rule(
                "health",
                &[
                    "biohacking",
                    "longevity",
                    "nutrition",
                    "meditation",
                    "mindfulness",
                    "intermittentfasting",
                    "wellness",
                ],
                &[
                    "health",
                    "healthy",
                    "sleep",
                    "fasting",
                    "sunlight",
                    "medicine",
                    "doctor",
                    "vitamin",
                    "protein",
                    "metabolism",
                    "mental",
                    "stress",
                    "recovery",
                    "calories",
                    "diet",
                ],
                &[],
                &[],
            ),
            rule(
                "books",
                &[
                    "bookstr",
                    "literature",
                    "audiobook",
                    "stoicism",
                    "philosophy",
                    "longform",
                    "biography",
                ],
                &[
                    "book", "books", "reading", "read", "novel", "author", "essay", "essays",
                    "history", "library", "kindle", "chapter", "quote", "writer",
                ],
                &[],
                &[],
            ),
            rule(
                "marketplace",
                &[
                    "shopstr",
                    "plebeianmarket",
                    "marketplace",
                    "forsale",
                    "classifieds",
                ],
                &[
                    "sale", "buy", "sell", "shipping", "price", "listing", "handmade", "merch",
                    "store", "order", "discount", "product",
                ],
                &["shopstr.store", "plebeian.market"],
                &[30402],
            ),
            rule(
                "memes",
                &[
                    "meme",
                    "memes",
                    "memestr",
                    "shitpost",
                    "catstr",
                    "dogstr",
                    "plebchain",
                ],
                &[
                    "lol",
                    "lmao",
                    "funny",
                    "joke",
                    "humor",
                    "comedy",
                    "laugh",
                    "hilarious",
                ],
                &[],
                &[],
            ),
        ]
    })
}

pub fn classify_post_topics(event: &StoredNostrEvent) -> Vec<String> {
    let rules = topic_rules();
    let mut scores: HashMap<&'static str, f64> = HashMap::new();
    for rule in rules {
        if rule.kinds.contains(&event.kind) {
            *scores.entry(rule.topic).or_insert(0.0) += 4.0;
        }
    }

    let mut tag_tokens: HashSet<String> = HashSet::new();
    let mut extra_texts: Vec<&str> = Vec::new();
    for tag in &event.tags {
        let Some(name) = tag.first().map(String::as_str) else {
            continue;
        };
        let Some(value) = tag.get(1).map(String::as_str) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match name {
            "t" => {
                tag_tokens.insert(fold_diacritics(value).trim_start_matches('#').to_owned());
            }
            "title" | "subject" | "summary" | "alt" => extra_texts.push(value),
            "imeta" => {
                for item in &tag[1..] {
                    if let Some(rest) = item.strip_prefix("alt ") {
                        extra_texts.push(rest);
                    }
                }
            }
            _ => {}
        }
    }

    let raw_content: &str = match event.content.char_indices().nth(6_000) {
        Some((idx, _)) => &event.content[..idx],
        None => &event.content,
    };
    let url_re = url_regex();
    let urls: Vec<String> = url_re
        .find_iter(raw_content)
        .map(|m| m.as_str().to_lowercase())
        .collect();

    for caps in hashtag_regex().captures_iter(raw_content) {
        if let Some(m) = caps.get(1) {
            tag_tokens.insert(fold_diacritics(m.as_str()));
        }
    }

    let no_refs = nostr_ref_regex().replace_all(raw_content, " ");
    let no_urls = url_re.replace_all(&no_refs, " ");
    let mut cleaned = String::with_capacity(no_urls.len() + 64);
    cleaned.push_str(&no_urls);
    for extra in &extra_texts {
        cleaned.push(' ');
        cleaned.push_str(extra);
    }

    let folded_clean = fold_diacritics(&cleaned);
    let mut content_tokens: HashSet<&str> = HashSet::new();
    for m in word_regex().find_iter(&folded_clean) {
        let w = m.as_str();
        if w.chars().count() >= 2 {
            content_tokens.insert(w);
        }
    }

    for rule in rules {
        let mut points = *scores.get(rule.topic).unwrap_or(&0.0);
        if tag_tokens.contains(rule.topic) {
            points += 4.0;
        }
        for tag in &tag_tokens {
            if rule.strong.contains(tag.as_str()) {
                points += 3.0;
            } else if rule.support.contains(tag.as_str()) {
                points += 1.5;
            }
        }
        if !rule.domains.is_empty() && !urls.is_empty() {
            'urls: for url in &urls {
                for &domain in rule.domains {
                    if url.contains(domain) {
                        points += 3.0;
                        break 'urls;
                    }
                }
            }
        }
        let mut strong_hits = 0usize;
        let mut support_hits = 0usize;
        for &token in &content_tokens {
            if rule.strong.contains(token) {
                strong_hits += 1;
                if strong_hits >= 2 {
                    break;
                }
            } else if rule.support.contains(token) {
                support_hits += 1;
            }
        }
        points += (strong_hits as f64) * 2.5;
        if support_hits >= 2 {
            points += (support_hits.min(4)) as f64;
        } else if support_hits == 1 && points > 0.0 {
            points += 1.0;
        }
        if points >= 2.5 {
            scores.insert(rule.topic, points);
        }
    }

    let mut ranked: Vec<(&'static str, f64)> = scores
        .into_iter()
        .filter(|(_, score)| *score >= 2.5)
        .collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });
    ranked.truncate(5);
    ranked.into_iter().map(|(t, _)| t.to_owned()).collect()
}

#[derive(Serialize)]
struct PostSearchDocumentValue<'a> {
    format: &'static str,
    event: &'a StoredNostrEvent,
}

pub fn create_enriched_post_search_document(
    raw_event: &StoredNostrEvent,
    names: &[String],
) -> SearchDocument {
    let event = StoredNostrEvent {
        id: raw_event.id.to_lowercase(),
        pubkey: raw_event.pubkey.to_lowercase(),
        created_at: raw_event.created_at,
        kind: raw_event.kind,
        tags: raw_event.tags.clone(),
        content: raw_event.content.clone(),
        sig: raw_event.sig.clone(),
    };

    let mut title = Vec::new();
    let mut alt_descriptions = Vec::new();
    let mut hashtags = Vec::new();
    for tag in &event.tags {
        let Some(k) = tag.first().map(String::as_str) else {
            continue;
        };
        match k {
            "subject" | "summary" | "title" => {
                if let Some(v) = tag.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    title.push(v.to_owned());
                }
            }
            "t" => {
                if let Some(v) = tag.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    hashtags.push(format!("#{}", v.trim_start_matches('#')));
                }
            }
            "alt" => {
                if let Some(v) = tag.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                    alt_descriptions.push(v.to_owned());
                }
            }
            "imeta" => {
                for item in &tag[1..] {
                    if let Some(rest) = item.strip_prefix("alt ") {
                        let trimmed = rest.trim();
                        if !trimmed.is_empty() {
                            alt_descriptions.push(trimmed.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut author = Vec::with_capacity(1 + names.len());
    author.push(event.pubkey.clone());
    for n in names {
        let trimmed = n.trim();
        if !trimmed.is_empty() {
            author.push(trimmed.to_owned());
        }
    }

    let mut content = Vec::with_capacity(1 + alt_descriptions.len());
    content.push(event.content.clone());
    content.extend(alt_descriptions.iter().cloned());

    let mut stem_inputs: Vec<&str> =
        Vec::with_capacity(1 + alt_descriptions.len() + title.len() + hashtags.len());
    stem_inputs.push(&event.content);
    for s in &alt_descriptions {
        stem_inputs.push(s);
    }
    for s in &title {
        stem_inputs.push(s);
    }
    for s in &hashtags {
        stem_inputs.push(s);
    }
    let stems = extract_stem_tokens(&stem_inputs, 256);
    let topics = classify_post_topics(&event);

    let mut fields = BTreeMap::new();
    fields.insert("author".to_owned(), author);
    fields.insert("content".to_owned(), content);
    fields.insert("hashtags".to_owned(), hashtags);
    fields.insert("stems".to_owned(), stems);
    fields.insert("title".to_owned(), title);
    fields.insert("topics".to_owned(), topics);

    let value = serde_json::to_string(&PostSearchDocumentValue {
        format: POST_SEARCH_DOCUMENT_FORMAT,
        event: &event,
    })
    .expect("serializing post search document");

    SearchDocument {
        id: event.id,
        fields,
        created_at: Some(event.created_at),
        value: Some(value),
    }
}
