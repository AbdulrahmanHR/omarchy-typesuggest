use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::typo;

#[derive(Debug, Clone, Default)]
pub struct WordCandidate {
    pub word: String,
    pub frequency: u64,
}

/// The words before the caret that condition a completion: `prev` is the word
/// right before the one being typed, `prev_prev` the one before that.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    pub prev: Option<String>,
    pub prev_prev: Option<String>,
}

impl Context {
    pub fn new(prev: Option<String>, prev_prev: Option<String>) -> Self {
        Self { prev, prev_prev }
    }
}

/// What the context tables said about one candidate, gathered in a single pass
/// so scoring never rescans a follower list.
#[derive(Debug, Clone, Copy, Default)]
struct Evidence {
    trigram: u32,
    bigram: u32,
    user: u32,
}

#[derive(Default)]
struct TrieNode {
    children: HashMap<char, TrieNode>,
    is_word: bool,
    frequency: u64,
    // Cached top candidates for instant O(prefix_length) retrieval
    top_candidates: Vec<WordCandidate>,
}

pub struct Dictionary {
    root: TrieNode,
    // Flat vocabulary list sorted by frequency for fast similarity/fuzzy matching fallback
    words: Vec<WordCandidate>,
    // Letter set of each entry in `words` (see `letter_bits`), kept contiguous so the typo scan can reject
    // most words without dereferencing their strings
    word_letters: Vec<u128>,
    // Sum of every word frequency, the denominator of the unigram order
    unigram_total: u64,
    // Preceding word -> sorted list of (follower_word, frequency)
    bigrams: HashMap<String, Vec<(String, u32)>>,
    // Sum of the kept counts per preceding word, the denominator of the bigram order
    bigram_totals: HashMap<String, u32>,
    // Two preceding words -> sorted list of (follower_word, frequency)
    trigrams: HashMap<(String, String), Vec<(String, u32)>>,
    // Sum of the kept counts per pair of preceding words
    trigram_totals: HashMap<(String, String), u32>,
    // User dynamically learned bigrams: preceding_word -> list of (follower_word, frequency)
    user_bigrams: HashMap<String, Vec<(String, u32)>>,
    // How a word is written when it is not all lowercase: names, places and the like ("london" ->
    // "London", "fbi" -> "FBI", "iphone" -> "iPhone"), keyed by the lowercase word
    spellings: HashMap<String, String>,
    // Words known only from the list of names, which are never learned: a name the frequency list
    // did not have says more about the user than about English
    names_only: HashSet<String>,
    learn_enabled: bool,
    // Fall back to similar words (typo correction) when no word starts with the prefix
    typo_correction: bool,
    // How far below the bar a correction may fall and still be shown (see `merge_typos`)
    typo_show_margin: f64,
    // Indices into `words` by first letter (frequency order), the anchor of the fast typo scan
    by_first_letter: HashMap<char, Vec<u32>>,
    // SymSpell-style delete keys of word prefixes: (hash, index into words), sorted
    sym_keys: Vec<(u32, u32)>,
    // Profanity, sexual slang and slurs (data/blocked_words.txt), never suggested while
    // `filter_offensive` is on
    blocked: HashSet<String>,
    filter_offensive: bool,
    ranking: Ranking,
}

/// How the three language-model orders are mixed when ranking candidates, and
/// how much an already-typed prefix lifts one.
///
/// Longer contexts are the more specific ones, so they carry more of the estimate.
/// The weights are renormalized over whichever orders have data for the sentence
/// in front of the caret, so a sentence the trigram table says nothing about is
/// scored by the bigram and unigram alone rather than being held to a standard it
/// cannot reach.
#[derive(Debug, Clone, Copy)]
pub struct Ranking {
    pub unigram: f64,
    pub bigram: f64,
    pub trigram: f64,
    /// Lift for how much of the word the user has already typed, relative to the
    /// language-model score. Scaled by word length so it ranks words against each
    /// other rather than long words against short ones.
    pub prefix_weight: f64,
    /// Added to a candidate the user has already chosen after the previous word.
    /// Learned phrases are counted in single digits, not the millions the corpus
    /// reaches, so they cannot be turned into a probability and get a flat priority.
    pub learned_bonus: f64,
    /// The three weights for a prediction, before any letter of the word is typed.
    /// With no prefix to narrow the candidates, the longest context is the best
    /// evidence and carries more of the estimate (measured with
    /// `examples/ranking_eval.rs` at prefix length 0).
    pub prediction_unigram: f64,
    pub prediction_bigram: f64,
    pub prediction_trigram: f64,
}

impl Default for Ranking {
    fn default() -> Self {
        Self {
            unigram: 0.20,
            bigram: 0.35,
            trigram: 0.45,
            prefix_weight: 0.8,
            learned_bonus: 1.0,
            prediction_unigram: 0.10,
            prediction_bigram: 0.20,
            prediction_trigram: 0.70,
        }
    }
}

/// Length of the common prefix of two words, in characters
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Spell `word` the way `typed` was spelled, so a suggestion fits the casing already on
/// screen: "prog" gives "program", "Prog" gives "Program" and "PROG" gives "PROGRAM".
/// Capitals inside the prefix are not copied letter by letter, so a held Shift ("THe")
/// or a typo correction is offered as a word ("They", not "THey"); identifiers get their
/// inner capitals from completing one segment at a time instead. A word with a spelling of its
/// own (a name, "London", or an acronym, "FBI") is written that way however it was typed.
fn match_case(typed: &str, word: &str, spelling: Option<&str>) -> String {
    // An all-capitals prefix means the whole word is an acronym or a constant ("DON'" too)
    let mut letters = typed.chars().filter(|c| c.is_alphabetic());
    if typed.chars().filter(|c| c.is_alphabetic()).nth(1).is_some()
        && letters.all(|c| c.is_uppercase())
    {
        return word.to_uppercase();
    }
    if let Some(spelling) = spelling {
        return spelling.to_string();
    }
    // A leading capital starts a sentence or a name; "I" and its contractions are the
    // pronoun however they were typed
    let capitalized = typed.chars().next().is_some_and(|c| c.is_uppercase());
    if capitalized || word == "i" || word.starts_with("i'") {
        let mut chars = word.chars();
        return match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => word.to_string(),
        };
    }
    word.to_string()
}

/// Order a follower list strongest first, breaking ties alphabetically, so the order
/// suggestions come back in never depends on how the table file happened to be sorted
fn sort_followers(followers: &mut [(String, u32)]) {
    followers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

/// Frequency given to a name the frequency list does not have, below that list's rarest word, so
/// such a name is offered once the prefix leaves few other words, never in place of a common one
const NAME_FREQUENCY: u64 = 100;

/// How many of the most frequent words for a prefix join the candidate pool.
/// All of them are scored, so this is headroom for the context tables to promote
/// a word that unigram frequency alone would not have put in front of the user.
const UNIGRAM_POOL: usize = 15;

/// Typo ranking weights (natural-log units): one full edit is worth this many nats of probability
const TYPO_PENALTY: f64 = 4.5;
/// How many typo candidates by frequency and distance get the full (context-aware) scoring
const TYPO_SHORTLIST: usize = 24;
/// Extra head start per letter a query is short of six: "lim" is far likelier a real start than "teh"
const SHORT_QUERY_BONUS: f64 = 1.0;
/// Head start for what the letters typed literally complete to
const LITERAL_BONUS: f64 = 2.0;
/// Most plausible (not strong) corrections shown beside the literal completions
const MAX_PLAUSIBLE_TYPOS: usize = 1;
/// A correction this close below the bar (in nats) still shows, after the best literal completion
const TYPO_SHOW_MARGIN: f64 = 4.0;
/// Extra head start when the typed text is itself a dictionary word
const EXACT_WORD_BONUS: f64 = 2.0;

impl Default for Dictionary {
    fn default() -> Self {
        Self::new()
    }
}

impl Dictionary {
    pub fn new() -> Self {
        Self {
            root: TrieNode::default(),
            words: Vec::new(),
            word_letters: Vec::new(),
            unigram_total: 0,
            bigrams: HashMap::new(),
            bigram_totals: HashMap::new(),
            trigrams: HashMap::new(),
            trigram_totals: HashMap::new(),
            user_bigrams: HashMap::new(),
            spellings: HashMap::new(),
            names_only: HashSet::new(),
            learn_enabled: true,
            typo_correction: true,
            typo_show_margin: TYPO_SHOW_MARGIN,
            by_first_letter: HashMap::new(),
            sym_keys: Vec::new(),
            blocked: HashSet::new(),
            filter_offensive: true,
            ranking: Ranking::default(),
        }
    }

    /// Replace the weights the suggestion ranking uses
    pub fn set_ranking(&mut self, ranking: Ranking) {
        self.ranking = ranking;
    }

    pub fn set_learning(&mut self, enabled: bool) {
        self.learn_enabled = enabled;
    }

    pub fn is_learning_enabled(&self) -> bool {
        self.learn_enabled
    }

    /// Tuning knob for the eval harness: how many nats below the bar a correction may fall and
    /// still be shown next to the literal completions (0 shows only the ones that beat the bar)
    #[doc(hidden)]
    pub fn set_typo_show_margin(&mut self, margin: f64) {
        self.typo_show_margin = margin;
    }

    /// Bytes held by the typo delete index (for the eval harness)
    #[doc(hidden)]
    pub fn typo_index_bytes(&self) -> usize {
        self.sym_keys.len() * std::mem::size_of::<(u32, u32)>()
    }

    pub fn set_typo_correction(&mut self, enabled: bool) {
        self.typo_correction = enabled;
    }

    /// Show a likely correction beside the literal completions (true), or only corrections
    /// that clearly beat them (false)
    pub fn set_show_corrections(&mut self, enabled: bool) {
        self.typo_show_margin = if enabled { TYPO_SHOW_MARGIN } else { 0.0 };
    }

    /// Leave the words in the blocked list out of suggestions (true) or offer them (false)
    pub fn set_filter_offensive(&mut self, enabled: bool) {
        self.filter_offensive = enabled;
    }

    /// Add the words of a blocked-words list: one lowercase word per line, `#` comments
    pub fn load_blocked_words(&mut self, text: &str) {
        for line in text.lines() {
            let word = line.trim();
            if !word.is_empty() && !word.starts_with('#') {
                self.blocked.insert(word.to_lowercase());
            }
        }
    }

    /// Suggest `word` even while offensive words are filtered: the user listed it themselves
    pub fn allow_word(&mut self, word: &str) {
        self.blocked.remove(&word.to_lowercase());
    }

    /// Whether `word` (lowercase) is kept out of suggestions, its possessive included
    fn is_blocked(&self, word: &str) -> bool {
        self.filter_offensive
            && (self.blocked.contains(word)
                || word
                    .strip_suffix("'s")
                    .is_some_and(|base| self.blocked.contains(base)))
    }

    /// Load names and other words always written with capitals, one per line as they are
    /// written ("London", "FBI", "iPhone"). Words the vocabulary lacks join it as rare words.
    pub fn load_proper_nouns(&mut self, text: &str) {
        for line in text.lines() {
            let spelling = line.trim();
            let lower = spelling.to_lowercase();
            if lower == spelling || !is_dictionary_word(&lower) {
                continue;
            }
            if !self.is_known_word(&lower) {
                self.insert(&lower, NAME_FREQUENCY);
                self.names_only.insert(lower.clone());
            }
            self.spellings.insert(lower, spelling.to_string());
        }
        self.rebuild_caches();
    }

    /// Write `word` the way it is given from now on when it has capitals ("Abdulrahman",
    /// "GraphQL"); a word given in lowercase keeps the spelling it has
    pub fn set_spelling(&mut self, word: &str) {
        let lower = word.to_lowercase();
        if lower != word {
            self.spellings.insert(lower, word.to_string());
        }
    }

    /// How `word` (lowercase) is written when that is not in lowercase, the possessive of a
    /// name included ("london's" -> "London's")
    fn spelling_of(&self, word: &str) -> Option<String> {
        if let Some(spelling) = self.spellings.get(word) {
            return Some(spelling.clone());
        }
        let base = word.strip_suffix("'s")?;
        self.spellings
            .get(base)
            .map(|spelling| format!("{spelling}'s"))
    }

    /// The vocabulary and language model built into the binary: the 50,000 most frequent
    /// words, the bigram and trigram tables, English contractions and the list of names
    pub fn embedded() -> Self {
        let mut dict = Self::from_frequency_text(include_str!("../data/en_50k.txt"));
        dict.load_bigrams_tsv(include_str!("../data/bigrams.tsv"));
        dict.load_trigrams_tsv(include_str!("../data/trigrams.tsv"));
        // The embedded data splits contractions ("don" + "'t"); restore them
        dict.add_english_contractions();
        // Names, places and acronyms are suggested with their capitals ("London", "FBI")
        dict.load_proper_nouns(include_str!("../data/proper_nouns.txt"));
        dict.load_blocked_words(include_str!("../data/blocked_words.txt"));
        dict
    }

    /// Load from embedded frequency text: each line is "word frequency"
    pub fn from_frequency_text(text: &str) -> Self {
        let mut dict = Self::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(word_str), Some(freq_str)) = (parts.next(), parts.next()) {
                let clean_word = word_str.trim().to_lowercase();
                if !is_dictionary_word(&clean_word) {
                    continue;
                }
                if let Ok(freq) = freq_str.parse::<u64>() {
                    dict.insert(&clean_word, freq);
                }
            }
        }
        dict.rebuild_caches();
        dict
    }

    /// Load bigrams from TSV formatted text: each line is "w1\tw2\tfrequency"
    pub fn load_bigrams_tsv(&mut self, text: &str) {
        for line in text.lines() {
            let mut parts = line.split('\t');
            if let (Some(w1), Some(w2), Some(freq_str)) = (parts.next(), parts.next(), parts.next())
                && let Ok(freq) = freq_str.parse::<u32>()
            {
                let entry = self.bigrams.entry(w1.to_string()).or_default();
                entry.push((w2.to_string(), freq));
            }
        }
        for followers in self.bigrams.values_mut() {
            sort_followers(followers);
        }
        self.rebuild_bigram_totals();
    }

    /// Load trigrams from TSV formatted text: each line is "w1\tw2\tw3\tfrequency"
    pub fn load_trigrams_tsv(&mut self, text: &str) {
        for line in text.lines() {
            let mut parts = line.split('\t');
            if let (Some(w1), Some(w2), Some(w3), Some(freq_str)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
                && let Ok(freq) = freq_str.parse::<u32>()
            {
                let entry = self
                    .trigrams
                    .entry((w1.to_string(), w2.to_string()))
                    .or_default();
                entry.push((w3.to_string(), freq));
            }
        }
        for followers in self.trigrams.values_mut() {
            sort_followers(followers);
        }
        self.rebuild_trigram_totals();
    }

    /// The bigram order is a distribution over the followers each word keeps, so
    /// every score needs the sum of those counts as its denominator.
    fn rebuild_bigram_totals(&mut self) {
        self.bigram_totals.clear();
        for (leader, followers) in &self.bigrams {
            let sum = followers.iter().map(|(_, f)| *f).sum();
            self.bigram_totals.insert(leader.clone(), sum);
        }
    }

    fn rebuild_trigram_totals(&mut self) {
        self.trigram_totals.clear();
        for (key, followers) in &self.trigrams {
            let sum = followers.iter().map(|(_, f)| *f).sum();
            self.trigram_totals.insert(key.clone(), sum);
        }
    }

    /// Load user custom learned bigrams from file
    pub fn load_user_bigrams_file(&mut self, path: &Path) {
        if let Ok(content) = std::fs::read_to_string(path) {
            for line in content.lines() {
                let mut parts = line.split('\t');
                if let (Some(w1), Some(w2), Some(freq_str)) =
                    (parts.next(), parts.next(), parts.next())
                    && let Ok(freq) = freq_str.trim().parse::<u32>()
                {
                    // The file is plain text the user (or a sync tool) may edit: only accept real
                    // words, since accepted suggestions are typed into apps, terminals included
                    let (w1, w2) = (w1.trim().to_lowercase(), w2.trim().to_lowercase());
                    if is_learnable_word(&w1) && is_learnable_word(&w2) {
                        self.user_bigrams.entry(w1).or_default().push((w2, freq));
                    }
                }
            }
        }
    }

    /// The learned phrases in the user_bigrams.tsv format
    pub fn user_bigrams_tsv(&self) -> String {
        let mut out = String::new();
        for (w1, followers) in &self.user_bigrams {
            for (w2, freq) in followers {
                out.push_str(&format!("{}\t{}\t{}\n", w1, w2, freq));
            }
        }
        out
    }

    /// Forget every learned phrase held in memory
    pub fn clear_user_bigrams(&mut self) {
        self.user_bigrams.clear();
    }

    /// Save user custom learned bigrams to file securely and atomically
    pub fn save_user_bigrams_file(&self, path: &Path) {
        write_user_bigrams_file(path, &self.user_bigrams_tsv());
    }

    /// Dynamically record a user's word transition into user_bigrams with bounded capacity
    pub fn record_user_bigram(&mut self, prev_word: &str, chosen_word: &str) {
        if !self.learn_enabled {
            return;
        }
        let p = prev_word.trim().to_lowercase();
        let c = chosen_word.trim().to_lowercase();
        // Only pairs of known words: names, codes and passphrase words are never remembered
        if p == c
            || !self.is_known_word(&p)
            || !self.is_known_word(&c)
            || self.names_only.contains(&p)
            || self.names_only.contains(&c)
        {
            return;
        }

        // Bounded capacity: cap total preceding words to 5000 to prevent unbounded memory and disk growth
        if self.user_bigrams.len() >= 5000
            && !self.user_bigrams.contains_key(&p)
            && let Some(evict_key) = self
                .user_bigrams
                .iter()
                .min_by_key(|(_, followers)| followers.iter().map(|(_, f)| *f).sum::<u32>())
                .map(|(k, _)| k.clone())
        {
            self.user_bigrams.remove(&evict_key);
        }

        let entry = self.user_bigrams.entry(p).or_default();
        if let Some(pos) = entry.iter().position(|(w, _)| w == &c) {
            entry[pos].1 = entry[pos].1.saturating_add(1);
            entry.sort_by_key(|a| std::cmp::Reverse(a.1));
        } else {
            entry.insert(0, (c, 1));
            // Cap followers per word at top 10
            if entry.len() > 10 {
                entry.truncate(10);
            }
        }
    }

    /// Add English contractions (don't, I'm, it's, ...) and drop the split halves and
    /// apostrophe-less spellings of them, in the vocabulary and the bigram model. The embedded word
    /// list was built from text where "don't" was split into "don" + "'t", so it holds no word with
    /// an apostrophe; call this after loading the embedded list and bigrams.
    pub fn add_english_contractions(&mut self) {
        let spellings: HashMap<&str, &str> = CONTRACTION_SPELLINGS.iter().copied().collect();
        for spelling in spellings.keys() {
            self.set_word_frequency(spelling, None);
        }
        // "don" in the source text is almost always the first half of "don't"
        if self.is_known_word("don") {
            self.set_word_frequency("don", Some(RARE_WORD_FREQUENCY));
        }
        for &(word, frequency) in CONTRACTIONS {
            self.insert(word, frequency);
        }

        // Bigram data whose tokenizer dropped contractions keeps only their rare apostrophe-less
        // spellings ("you dont"). Scale those up by how much rarer the spellings are there than
        // the contractions are in the word list; the median over all contractions keeps rare
        // spellings from skewing it. Contractions the bigram data already has (with the
        // apostrophe) need no help, and their stray apostrophe-less typos are merged unscaled.
        let unigram_total: f64 = self.words.iter().map(|w| w.frequency as f64).sum();
        let mut as_follower: HashMap<&str, f64> = HashMap::new();
        let mut native: HashSet<String> = HashSet::new();
        let mut bigram_total = 0.0;
        for followers in self.bigrams.values() {
            for (follower, count) in followers {
                bigram_total += f64::from(*count);
                if let Some((spelling, _)) = spellings.get_key_value(follower.as_str()) {
                    *as_follower.entry(spelling).or_default() += f64::from(*count);
                } else if follower.contains('\'') {
                    native.insert(follower.clone());
                }
            }
        }
        let needs_scaling = |spelling: &str| !native.contains(spellings[spelling]);
        let mut factors: Vec<f64> = as_follower
            .iter()
            .filter(|(spelling, _)| needs_scaling(spelling))
            .filter_map(|(spelling, seen)| {
                let contraction = spellings[spelling];
                let frequency = CONTRACTIONS.iter().find(|(c, _)| *c == contraction)?.1 as f64;
                Some((frequency / unigram_total) / (seen / bigram_total))
            })
            .filter(|f| f.is_finite() && *f > 0.0)
            .collect();
        factors.sort_by(f64::total_cmp);
        let scale = factors
            .get(factors.len() / 2)
            .copied()
            .unwrap_or(1.0)
            .max(1.0);

        // Re-key the bigram model on the contractions, merging counts, keeping followers sorted
        let canonical = |w: &str| {
            spellings
                .get(w)
                .map_or_else(|| w.to_string(), |c| c.to_string())
        };
        let scale_count = |word: &str, count: u32| {
            if spellings.contains_key(word) && needs_scaling(word) {
                (f64::from(count) * scale).min(f64::from(u32::MAX)) as u32
            } else {
                count
            }
        };
        let merge_followers = |followers: Vec<(String, u32)>| {
            let mut merged: HashMap<String, u32> = HashMap::new();
            for (follower, count) in followers {
                let slot = merged.entry(canonical(&follower)).or_default();
                *slot = slot.saturating_add(scale_count(&follower, count));
            }
            let mut merged: Vec<(String, u32)> = merged.into_iter().collect();
            sort_followers(&mut merged);
            merged
        };

        // Re-keying is only needed where a contraction is actually involved, which is a tiny
        // minority of contexts. A context has to be rebuilt when a contraction appears anywhere
        // in it, and also when it is keyed by one, because some other context's apostrophe-less
        // spelling merges onto it. The scan above already saw every bigram follower, so the words
        // that really occur as followers are known without re-testing the whole trigram table.
        // One set for "is this word part of a contraction", so the scan below that walks every
        // context in the table asks a single question of each word it passes
        let contractions: HashSet<&str> = spellings.values().copied().collect();
        let contract_words: HashSet<&str> = spellings
            .keys()
            .chain(contractions.iter())
            .copied()
            .collect();
        let mut follower_merges: HashSet<&str> = as_follower.keys().copied().collect();
        follower_merges.extend(native.iter().map(String::as_str));
        let touched = |key: &str, followers: &[(String, u32)]| {
            contract_words.contains(key)
                || followers
                    .iter()
                    .any(|(f, _)| follower_merges.contains(f.as_str()))
        };

        // Moving just the affected contexts leaves every other one in place, so startup
        // doesn't rebuild the whole table
        let mut merged: HashMap<String, Vec<(String, u32)>> = HashMap::new();
        let affected: Vec<String> = self
            .bigrams
            .iter()
            .filter(|(leader, followers)| touched(leader, followers))
            .map(|(leader, _)| leader.clone())
            .collect();
        for leader in affected {
            let followers = self
                .bigrams
                .remove(&leader)
                .expect("key was just collected from the map");
            merged
                .entry(canonical(&leader))
                .or_default()
                .extend(followers);
            self.bigram_totals.remove(&leader);
        }
        for (leader, followers) in merged {
            let followers = merge_followers(followers);
            let total: u32 = followers.iter().map(|(_, count)| *count).sum();
            self.bigrams.insert(leader.clone(), followers);
            self.bigram_totals.insert(leader, total);
        }

        // The trigram model is re-keyed the same way, or "you don't know" would
        // look for a triple the table files under "you dont know" and miss it
        let mut merged_triples: HashMap<(String, String), Vec<(String, u32)>> = HashMap::new();
        let affected: Vec<(String, String)> = self
            .trigrams
            .iter()
            .filter(|((first, second), followers)| {
                touched(first, followers) || touched(second, followers)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in affected {
            let followers = self
                .trigrams
                .remove(&key)
                .expect("key was just collected from the map");
            merged_triples
                .entry((canonical(&key.0), canonical(&key.1)))
                .or_default()
                .extend(followers);
            self.trigram_totals.remove(&key);
        }
        for (key, followers) in merged_triples {
            let followers = merge_followers(followers);
            let total: u32 = followers.iter().map(|(_, count)| *count).sum();
            self.trigrams.insert(key.clone(), followers);
            self.trigram_totals.insert(key, total);
        }

        self.rebuild_caches();
    }

    /// Set a word's frequency, or remove it from the vocabulary with `None`
    fn set_word_frequency(&mut self, word: &str, frequency: Option<u64>) {
        let mut node = &mut self.root;
        for ch in word.chars() {
            match node.children.get_mut(&ch) {
                Some(next) => node = next,
                None => return,
            }
        }
        node.is_word = frequency.is_some();
        node.frequency = frequency.unwrap_or(0);
    }

    /// Whether `word` (lowercase) is in the vocabulary, including the user's custom words
    pub fn is_known_word(&self, word: &str) -> bool {
        self.node(word).is_some_and(|node| node.is_word)
    }

    /// Frequency of `word` (lowercase), or None when it is not in the vocabulary
    pub fn frequency_of(&self, word: &str) -> Option<u64> {
        self.node(word)
            .filter(|node| node.is_word)
            .map(|node| node.frequency)
    }

    fn node(&self, word: &str) -> Option<&TrieNode> {
        let mut node = &self.root;
        for ch in word.chars() {
            node = node.children.get(&ch)?;
        }
        Some(node)
    }

    pub fn insert(&mut self, word: &str, frequency: u64) {
        let mut node = &mut self.root;
        for ch in word.chars() {
            node = node.children.entry(ch).or_default();
        }
        node.is_word = true;
        node.frequency = node.frequency.max(frequency);
    }

    /// Rebuilds top_candidates cache down the trie and updates flat word vocabulary
    pub fn rebuild_caches(&mut self) {
        self.words = Self::rebuild_node_cache(&mut self.root, "");
        self.word_letters = self.words.iter().map(|w| letter_bits(&w.word)).collect();
        self.unigram_total = self.words.iter().map(|w| w.frequency).sum();
        self.build_sym_keys();
        self.by_first_letter.clear();
        for (i, w) in self.words.iter().enumerate() {
            if let Some(c) = w.word.chars().next() {
                self.by_first_letter.entry(c).or_default().push(i as u32);
            }
        }
    }

    fn rebuild_node_cache(node: &mut TrieNode, current_prefix: &str) -> Vec<WordCandidate> {
        let mut all_words = Vec::new();

        if node.is_word {
            all_words.push(WordCandidate {
                word: current_prefix.to_string(),
                frequency: node.frequency,
            });
        }

        for (&ch, child) in node.children.iter_mut() {
            let mut next_prefix = current_prefix.to_string();
            next_prefix.push(ch);
            let child_words = Self::rebuild_node_cache(child, &next_prefix);
            all_words.extend(child_words);
        }

        // Sort descending by frequency
        all_words.sort_by_key(|a| std::cmp::Reverse(a.frequency));
        all_words.dedup_by(|a, b| a.word == b.word);

        // Keep top 15 in cache
        node.top_candidates = all_words.iter().take(15).cloned().collect();

        all_words
    }

    /// Unigram-only Trie candidate lookup
    fn suggest_unigram(&self, lower_prefix: &str, limit: usize) -> Vec<String> {
        let mut node = &self.root;
        for ch in lower_prefix.chars() {
            if let Some(next) = node.children.get(&ch) {
                node = next;
            } else {
                return Vec::new();
            }
        }
        node.top_candidates
            .iter()
            .take(limit)
            .map(|c| c.word.clone())
            .collect()
    }

    /// Suggest top `limit` completions for `prefix`, ranked by an interpolated
    /// unigram / bigram / trigram estimate for the words in `ctx`.
    ///
    /// Candidates come from the three context tables and from the trie, then every
    /// one of them is scored: raw counts from tables of very different sizes are
    /// not comparable, so each order is turned into a probability over its own
    /// context first and only then mixed together.
    pub fn suggest(&self, prefix: &str, ctx: &Context, limit: usize) -> Vec<String> {
        self.suggest_with(prefix, ctx, limit, true)
    }

    /// The words most likely to come next after the words in `ctx`, before any letter of it is
    /// typed. Only words the context tables or the learned phrases expect there are offered:
    /// without a word before the caret, or one the tables know nothing about, there are none.
    pub fn predict_next(&self, ctx: &Context, limit: usize) -> Vec<String> {
        self.suggest_with("", ctx, limit, true)
    }

    /// [`Dictionary::suggest`] for a word (`whole_word` true) or for a later segment of an
    /// identifier ("Prog" in "myProg", "john" in "get_john"). A segment gets no typo fallback
    /// for a prefix no word starts with (the fallback also stays out while typo correction is
    /// turned off), and is never spelled as a name: its case is the identifier's. An empty
    /// prefix predicts the next word from the context alone (see [`Dictionary::predict_next`]).
    pub fn suggest_with(
        &self,
        prefix: &str,
        ctx: &Context,
        limit: usize,
        whole_word: bool,
    ) -> Vec<String> {
        if prefix.is_empty() && ctx.prev.is_none() {
            return Vec::new();
        }

        // Apps that auto-insert typographic quotes type ’ for '
        let lower_prefix = prefix.to_lowercase().replace('\u{2019}', "'");
        let mut evidence: HashMap<String, Evidence> = HashMap::new();

        // 1. Every word the context tables expect here and that starts with the
        //    prefix. These are the candidates unigram frequency alone would miss,
        //    so they join the pool even when they are not among the most frequent
        //    words for the prefix.
        if let Some(prev) = &ctx.prev {
            if let Some(prev_prev) = &ctx.prev_prev
                && let Some(followers) = self.trigrams.get(&(prev_prev.clone(), prev.clone()))
            {
                for (follower, count) in followers {
                    if follower.starts_with(&lower_prefix) {
                        evidence.entry(follower.clone()).or_default().trigram = *count;
                    }
                }
            }
            if self.learn_enabled
                && let Some(user_followers) = self.user_bigrams.get(prev)
            {
                for (follower, count) in user_followers {
                    if follower.starts_with(&lower_prefix) {
                        let slot = evidence.entry(follower.clone()).or_default();
                        slot.user = slot.user.max(*count);
                    }
                }
            }
            if let Some(followers) = self.bigrams.get(prev) {
                for (follower, count) in followers {
                    if follower.starts_with(&lower_prefix) {
                        evidence.entry(follower.clone()).or_default().bigram = *count;
                    }
                }
            }
        }

        // 2. The most frequent words for the prefix, which is the whole vocabulary
        //    when there is no context to condition on. A prediction with no prefix takes
        //    only the words the context expects: the most frequent words of English ("the",
        //    "of") are no guess at what comes next.
        if !lower_prefix.is_empty() {
            let unigram_pool = self.suggest_unigram(&lower_prefix, UNIGRAM_POOL);
            for cand in &unigram_pool {
                evidence.entry(cand.clone()).or_default();
            }
        }

        // 3. Score them all together and keep the best. The word already typed is no
        //    suggestion, unless it is a name typed without its capitals ("london")
        let spelling = |word: &str| {
            if whole_word {
                self.spelling_of(word)
            } else {
                None
            }
        };
        let mut ranked: Vec<(f64, &String)> = evidence
            .iter()
            .filter(|(word, _)| !self.is_blocked(word))
            .filter(|(word, _)| {
                *word != &lower_prefix
                    || spelling(word)
                        .is_some_and(|written| match_case(prefix, word, Some(&written)) != prefix)
            })
            .map(|(word, ev)| (self.score(word, &lower_prefix, ctx, *ev), word))
            .collect();
        // Ties fall back to the words themselves, so the bar never reorders itself
        // between two identical requests
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));

        let mut results: Vec<String> = ranked
            .into_iter()
            .take(limit)
            .map(|(_, word)| word.clone())
            .collect();

        // 4. Typo fallback
        if self.typo_correction
            && whole_word
            && lower_prefix.chars().count() >= 2
            && lower_prefix.chars().any(|c| c.is_ascii_alphabetic())
        {
            results = self.merge_typos(&lower_prefix, ctx, limit, results);
        }

        // 5. Format casing to match the user's typed prefix
        results
            .into_iter()
            .take(limit)
            .map(|cand| match_case(prefix, &cand, spelling(&cand).as_deref()))
            .collect()
    }

    /// Interpolated estimate that `word` is the completion, plus the lift for how
    /// much of it the user has already typed.
    ///
    /// Each order contributes its share of the total and is renormalized over the
    /// orders whose context actually exists, so a sentence the trigram table says
    /// nothing about is scored by the bigram and unigram alone instead of being
    /// held to a standard it cannot reach.
    fn score(&self, word: &str, prefix: &str, ctx: &Context, ev: Evidence) -> f64 {
        let mut weighted = 0.0;
        let mut weight = 0.0;
        let r = &self.ranking;
        let (unigram_weight, bigram_weight, trigram_weight) = if prefix.is_empty() {
            (
                r.prediction_unigram,
                r.prediction_bigram,
                r.prediction_trigram,
            )
        } else {
            (r.unigram, r.bigram, r.trigram)
        };

        // Every candidate is held to the unigram order, a word the dictionary does not
        // know (a possessive from the context tables, say) with a frequency of zero, so
        // that the renormalization below is the same for all candidates in this context
        if self.unigram_total > 0 {
            let frequency = self.frequency_of(word).unwrap_or(0);
            weighted += unigram_weight * (frequency as f64 / self.unigram_total as f64);
            weight += unigram_weight;
        }

        if let Some(prev) = &ctx.prev {
            if let Some(&total) = self.bigram_totals.get(prev)
                && total > 0
            {
                weighted += bigram_weight * (ev.bigram as f64 / total as f64);
                weight += bigram_weight;
            }
            if let Some(prev_prev) = &ctx.prev_prev
                && let Some(&total) = self.trigram_totals.get(&(prev_prev.clone(), prev.clone()))
                && total > 0
            {
                weighted += trigram_weight * (ev.trigram as f64 / total as f64);
                weight += trigram_weight;
            }
        }

        if weight == 0.0 {
            return 0.0;
        }
        let mut score = weighted / weight;

        // A longer typed prefix means a more specific guess. Scaled by word length
        // so this ranks words against each other, not long words against short ones.
        let word_len = word.chars().count();
        if word_len > 0 {
            let typed = common_prefix_len(prefix, word) as f64;
            score *= 1.0 + self.ranking.prefix_weight * (typed / word_len as f64);
        }

        if ev.user > 0 {
            score += self.ranking.learned_bonus;
        }
        score
    }

    /// Typo candidates for `query`, best first, each with `ln(probability) - TYPO_PENALTY * edits`.
    fn typo_candidates(
        &self,
        query: &str,
        ctx: &Context,
        min_freq: u64,
        loose: bool,
    ) -> Vec<(String, f64)> {
        let q: Vec<char> = query.chars().collect();
        let q_len = q.len();
        // With nothing else to show, a word two edits away is still worth offering
        let cap = if loose && q_len >= 4 {
            typo::cap_for(q_len).max(20)
        } else {
            typo::cap_for(q_len)
        };
        let max_missing = (cap / 10) as usize;
        let mut found: Vec<(u32, u16)> = Vec::new(); // (index into words, distance)
        let mut extra: Vec<(String, u16)> = Vec::new(); // followers named by the context tables

        let mut w_chars: Vec<char> = Vec::with_capacity(40);
        let check = |idx: usize, found: &mut Vec<(u32, u16)>, w_chars: &mut Vec<char>| {
            let item = &self.words[idx];
            let w_len = item.word.len();
            if item.frequency < min_freq {
                return;
            }
            if w_len + max_missing < q_len || w_len > q_len + 10 {
                return;
            }
            let letters = self.word_letters[idx];
            let missing = q.iter().filter(|&&c| letters & letter_bit(c) == 0).count();
            if missing > max_missing {
                return;
            }
            w_chars.clear();
            w_chars.extend(item.word.chars());
            let dist = typo::weighted_prefix_distance(&q, w_chars, cap);
            if dist <= cap {
                found.push((idx as u32, dist));
            }
        };

        if q_len >= 3 {
            let mut ids = Vec::new();
            self.sym_lookup(&q, &mut ids);
            for idx in ids {
                check(idx as usize, &mut found, &mut w_chars);
            }
        } else {
            // Too short for the delete index: scan the words that start with the first letter
            // typed, or with the second one (a swapped or extra first letter)
            let mut firsts = vec![q[0]];
            if q_len > 1 && q[1] != q[0] {
                firsts.push(q[1]);
            }
            for f in firsts {
                if let Some(bucket) = self.by_first_letter.get(&f) {
                    for &idx in bucket {
                        // Frequency order: nothing after this can reach `min_freq`
                        if self.words[idx as usize].frequency < min_freq {
                            break;
                        }
                        check(idx as usize, &mut found, &mut w_chars);
                    }
                }
            }
        }

        if let Some(prev) = &ctx.prev {
            let mut lists: Vec<&Vec<(String, u32)>> = Vec::new();
            if let Some(pp) = &ctx.prev_prev
                && let Some(f) = self.trigrams.get(&(pp.clone(), prev.clone()))
            {
                lists.push(f);
            }
            if let Some(f) = self.user_bigrams.get(prev) {
                lists.push(f);
            }
            if let Some(f) = self.bigrams.get(prev) {
                lists.push(f);
            }
            for list in lists {
                for (follower, _) in list {
                    w_chars.clear();
                    w_chars.extend(follower.chars());
                    let dist = typo::weighted_prefix_distance(&q, &w_chars, cap);
                    if dist <= cap {
                        extra.push((follower.clone(), dist));
                    }
                }
            }
        }

        let mut seen: HashSet<String> = HashSet::new();
        let mut scored: Vec<(String, f64)> = Vec::new();
        let mut consider = |word: &str, dist: u16, scored: &mut Vec<(String, f64)>| {
            if word == query || !seen.insert(word.to_string()) || self.is_blocked(word) {
                return;
            }
            let ev = self.evidence_of(word, ctx);
            let p = self.score(word, query, ctx, ev).max(1e-12);
            scored.push((
                word.to_string(),
                p.ln() - TYPO_PENALTY * f64::from(dist) / 10.0,
            ));
        };
        // Full scoring (context lookups) is dear, so only the best few by frequency and distance get it
        if found.len() > TYPO_SHORTLIST {
            let rough = |&(idx, dist): &(u32, u16)| {
                (self.words[idx as usize].frequency.max(1) as f64).ln()
                    - TYPO_PENALTY * f64::from(dist) / 10.0
            };
            found.select_nth_unstable_by(TYPO_SHORTLIST, |a, b| rough(b).total_cmp(&rough(a)));
            found.truncate(TYPO_SHORTLIST);
        }
        for &(idx, dist) in &found {
            consider(&self.words[idx as usize].word, dist, &mut scored);
        }
        for (word, dist) in &extra {
            consider(word, *dist, &mut scored);
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored
    }

    fn sym_hash(chars: &[char], skip: usize) -> u32 {
        let mut h: u32 = 0x811c_9dc5 ^ (chars.len() as u32);
        for (i, &c) in chars.iter().enumerate() {
            if i == skip {
                continue;
            }
            h = (h ^ c as u32).wrapping_mul(0x0100_0193);
        }
        h ^ (h >> 15)
    }

    /// Keys for the first 3..=6 letters of every word: the prefix itself and each way to delete one letter
    pub fn build_sym_keys(&mut self) {
        let mut keys: Vec<(u32, u32)> = Vec::with_capacity(self.words.len() * 22);
        for (idx, item) in self.words.iter().enumerate() {
            let chars: Vec<char> = item.word.chars().take(6).collect();
            let full = item.word.chars().count();
            for l in 3..=6usize {
                if l > full {
                    break;
                }
                let pre = &chars[..l];
                keys.push((Self::sym_hash(pre, usize::MAX), idx as u32));
                for skip in 0..l {
                    keys.push((Self::sym_hash(&pre[..l], skip), idx as u32));
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        keys.shrink_to_fit();
        self.sym_keys = keys;
    }

    fn sym_lookup(&self, q: &[char], out: &mut Vec<u32>) {
        let m = q.len().min(5);
        let pre = &q[..m];
        let mut probe = |h: u32| {
            let start = self.sym_keys.partition_point(|&(k, _)| k < h);
            for &(k, idx) in &self.sym_keys[start..] {
                if k != h {
                    break;
                }
                out.push(idx);
            }
        };
        probe(Self::sym_hash(pre, usize::MAX));
        for skip in 0..m {
            probe(Self::sym_hash(pre, skip));
        }
        out.sort_unstable();
        out.dedup();
    }

    /// What the context tables say about `word` after `ctx`
    fn evidence_of(&self, word: &str, ctx: &Context) -> Evidence {
        let mut ev = Evidence::default();
        if let Some(prev) = &ctx.prev {
            if let Some(pp) = &ctx.prev_prev
                && let Some(f) = self.trigrams.get(&(pp.clone(), prev.clone()))
                && let Some((_, c)) = f.iter().find(|(w, _)| w == word)
            {
                ev.trigram = *c;
            }
            if self.learn_enabled
                && let Some(f) = self.user_bigrams.get(prev)
                && let Some((_, c)) = f.iter().find(|(w, _)| w == word)
            {
                ev.user = *c;
            }
            if let Some(f) = self.bigrams.get(prev)
                && let Some((_, c)) = f.iter().find(|(w, _)| w == word)
            {
                ev.bigram = *c;
            }
        }
        ev
    }

    /// Put typo corrections into `results` (the prefix completions of `query`).
    /// - No completion at all: the corrections are all there is.
    /// - A strong correction, much more probable than what the letters typed would literally
    ///   complete to ("teh" -> "the", not "Tehran"), goes first.
    /// - A plausible one, within `typo_show_margin` below that bar, is shown too, right after the
    ///   best literal completion, in place of the weakest one. The literal reading keeps slot 1.
    fn merge_typos(
        &self,
        query: &str,
        ctx: &Context,
        limit: usize,
        results: Vec<String>,
    ) -> Vec<String> {
        // How likely the literal reading is: the best completion (or the word itself)
        let total = self.unigram_total.max(1) as f64;
        let literal = |w: &str| (self.frequency_of(w).unwrap_or(1).max(1) as f64 / total).ln();
        let mut best = results.iter().map(|w| literal(w)).fold(f64::MIN, f64::max);
        if let Some(f) = self.frequency_of(query) {
            best = best.max((f.max(1) as f64 / total).ln() + EXACT_WORD_BONUS);
        }
        if best == f64::MIN {
            // Nothing the letters typed could literally become: corrections are all there is
            let typos = self.typo_candidates(query, ctx, 0, true);
            return typos.into_iter().take(limit).map(|(w, _)| w).collect();
        }
        let short = (6usize.saturating_sub(query.chars().count())) as f64;
        let bar = best + LITERAL_BONUS + SHORT_QUERY_BONUS * short;
        let show = bar - self.typo_show_margin.max(0.0);
        // A correction must reach `show` after paying for at least the cheapest slip (and gets up
        // to a 1.8x lift from the letters it shares), so rarer words are not worth looking at
        let floor = (show + TYPO_PENALTY * 0.5 - 0.6).exp() * total;
        let typos = self.typo_candidates(query, ctx, floor as u64, false);
        if results.is_empty() {
            // A complete word with nothing after it: only fairly likely corrections of it show
            return typos
                .into_iter()
                .filter(|(_, s)| *s > show)
                .take(limit)
                .map(|(w, _)| w)
                .collect();
        }
        let mut strong: Vec<String> = Vec::new();
        let mut plausible: Vec<String> = Vec::new();
        for (w, s) in typos {
            if s > bar {
                if strong.len() < limit {
                    strong.push(w);
                }
            } else if s > show && plausible.len() < MAX_PLAUSIBLE_TYPOS {
                plausible.push(w);
            }
        }
        let mut merged = strong;
        merged.truncate(limit);
        let lead = merged.len();
        for r in results {
            if merged.len() >= limit {
                break;
            }
            if !merged.contains(&r) {
                merged.push(r);
            }
        }
        // Slot 1 stays with whatever leads (the strong corrections, else the best literal)
        if limit >= 2 {
            let mut at = lead + 1;
            for p in plausible {
                if merged.contains(&p) {
                    continue;
                }
                let slot = at.min(limit - 1);
                merged.insert(slot.min(merged.len()), p);
                merged.truncate(limit);
                at += 1;
            }
        }
        merged
    }
}

/// Frequency given to a word that only looks common because it is half of a split contraction
const RARE_WORD_FREQUENCY: u64 = 20_000;

/// English contractions and their frequencies, estimated from the embedded list's own counts.
/// That list was built from text where contractions were split ("don't" = "don" + "'t"):
/// - n't forms whose first half is not a word (didn, isn, ...): the count of that half
/// - can't and won't: the rest of the "'t" count, in the ratio of their apostrophe-less spellings
/// - I'm: the whole "'m" count
/// - others: the apostrophe-less spelling's count times the list's typical ratio of about 720
///   correct uses per apostrophe-less one, or a share of the "'s" / "'re" / "'ll" / "'ve" / "'d"
///   counts where that spelling is itself a word (its, ill, well, ...)
/// - y'all, o'clock, ma'am: the counts of "'all", "'clock", "'am"
///
/// Being derived from FrequencyWords' data, this table is CC BY-SA 4.0 (see data/README.md).
const CONTRACTIONS: &[(&str, u64)] = &[
    ("don't", 4_158_644),
    ("didn't", 1_100_643),
    ("doesn't", 471_037),
    ("isn't", 429_536),
    ("wasn't", 312_240),
    ("wouldn't", 288_422),
    ("haven't", 258_463),
    ("couldn't", 233_368),
    ("aren't", 178_286),
    ("ain't", 166_551),
    ("shouldn't", 117_029),
    ("weren't", 88_427),
    ("hasn't", 70_449),
    ("hadn't", 44_545),
    ("mustn't", 17_276),
    ("needn't", 5_234),
    ("can't", 875_213),
    ("won't", 813_607),
    ("shan't", 5_000),
    ("i'm", 4_386_306),
    ("it's", 3_500_000),
    ("that's", 2_783_520),
    ("what's", 1_792_800),
    ("let's", 900_000),
    ("he's", 831_600),
    ("there's", 713_520),
    ("she's", 471_600),
    ("who's", 300_000),
    ("where's", 131_760),
    ("here's", 117_360),
    ("how's", 100_000),
    ("you're", 1_110_240),
    ("we're", 1_000_000),
    ("they're", 339_120),
    ("i'll", 1_300_000),
    ("we'll", 450_000),
    ("you'll", 280_800),
    ("it'll", 200_000),
    ("he'll", 200_000),
    ("they'll", 180_000),
    ("she'll", 100_000),
    ("that'll", 100_000),
    ("there'll", 20_000),
    ("who'll", 15_000),
    ("i've", 714_960),
    ("we've", 300_000),
    ("you've", 275_040),
    ("they've", 150_000),
    ("would've", 80_000),
    ("could've", 60_000),
    ("should've", 60_000),
    ("must've", 40_000),
    ("might've", 20_000),
    ("i'd", 400_000),
    ("you'd", 200_000),
    ("he'd", 100_000),
    ("we'd", 100_000),
    ("they'd", 80_000),
    ("she'd", 60_000),
    ("that'd", 40_000),
    ("it'd", 30_000),
    ("who'd", 20_000),
    ("there'd", 10_000),
    ("ma'am", 76_751),
    ("y'all", 30_283),
    ("o'clock", 22_311),
];

/// Words in the embedded list that are only the first half of a split contraction, or a
/// spelling of one without its apostrophe, and the contraction they stand for. Spellings that
/// are also real words (its, lets, ill, well, were, wed, hell, shell, id) are kept.
const CONTRACTION_SPELLINGS: &[(&str, &str)] = &[
    ("didn", "didn't"),
    ("doesn", "doesn't"),
    ("isn", "isn't"),
    ("wasn", "wasn't"),
    ("aren", "aren't"),
    ("weren", "weren't"),
    ("haven", "haven't"),
    ("hasn", "hasn't"),
    ("hadn", "hadn't"),
    ("couldn", "couldn't"),
    ("wouldn", "wouldn't"),
    ("shouldn", "shouldn't"),
    ("mustn", "mustn't"),
    ("needn", "needn't"),
    ("ain", "ain't"),
    ("dont", "don't"),
    ("cant", "can't"),
    ("wont", "won't"),
    ("didnt", "didn't"),
    ("doesnt", "doesn't"),
    ("isnt", "isn't"),
    ("wasnt", "wasn't"),
    ("arent", "aren't"),
    ("werent", "weren't"),
    ("havent", "haven't"),
    ("hasnt", "hasn't"),
    ("hadnt", "hadn't"),
    ("couldnt", "couldn't"),
    ("wouldnt", "wouldn't"),
    ("shouldnt", "shouldn't"),
    ("aint", "ain't"),
    ("im", "i'm"),
    ("ive", "i've"),
    ("youre", "you're"),
    ("youve", "you've"),
    ("youll", "you'll"),
    ("theyre", "they're"),
    ("theyve", "they've"),
    ("theyll", "they'll"),
    ("thats", "that's"),
    ("whats", "what's"),
    ("hes", "he's"),
    ("shes", "she's"),
    ("theres", "there's"),
    ("heres", "here's"),
    ("wheres", "where's"),
    ("whos", "who's"),
];

/// One of 128 bits standing for `c`. ASCII letters get their own bit; other characters share
/// bits, which only weakens the "letter is missing" bound, never breaks it.
fn letter_bit(c: char) -> u128 {
    1 << (c as u32 & 127)
}

/// Bit set of the characters in `word` (see [`letter_bit`])
fn letter_bits(word: &str) -> u128 {
    word.chars().fold(0, |set, c| set | letter_bit(c))
}

/// A word worth suggesting from the frequency list: letters, with apostrophes or hyphens only
/// between letters (good-bye, o'clock). Leaves out contraction halves ('t, 's), backtick
/// variants (don`t), stutter fragments (i-), abbreviations with dots and anything with digits.
fn is_dictionary_word(word: &str) -> bool {
    let chars: Vec<char> = word.chars().collect();
    chars.len() >= 2
        && chars.first().is_some_and(|c| c.is_alphabetic())
        && chars.last().is_some_and(|c| c.is_alphabetic())
        && chars.windows(2).all(|pair| {
            let separator = |c: char| c == '\'' || c == '-';
            pair.iter().all(|&c| c.is_alphabetic() || separator(c))
                && !(separator(pair[0]) && separator(pair[1]))
        })
}

/// A word that may be stored in, or loaded from, the learned phrases file
pub fn is_learnable_word(word: &str) -> bool {
    (2..=64).contains(&word.chars().count()) && word.chars().all(|c| c.is_alphabetic() || c == '\'')
}

/// Atomically replace `path` with `content` (mode 0600). The temporary file is created fresh and
/// never through a symlink, and is removed if anything fails.
pub fn write_user_bigrams_file(path: &Path, content: &str) {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let temp_path = path.with_extension("tsv.tmp");
    // Removing first unlinks a leftover (or planted symlink) itself, never its target
    let _ = std::fs::remove_file(&temp_path);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&temp_path)
        .and_then(|mut file| {
            file.write_all(content.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp_path, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
}

/// Computes minimum Damerau-Levenshtein distance between query and candidate word (or prefixes of candidate word).
/// Distances above `max_dist` are only guaranteed to be reported as some value greater than `max_dist`.
///
/// This runs against every vocabulary word on a typo search, so it keeps just three rolling
/// rows on the stack and stops as soon as no alignment can come back within `max_dist`.
pub fn min_prefix_or_word_distance(
    query_chars: &[char],
    word_chars: &[char],
    max_dist: usize,
) -> usize {
    let q_len = query_chars.len();
    let w_len = word_chars.len();

    if q_len == 0 {
        return w_len;
    }
    if w_len == 0 {
        return q_len;
    }

    // Only inspect word prefix up to q_len + 3
    let max_check_len = (q_len + 3).min(w_len);
    if max_check_len > 32 || q_len > 32 {
        return max_dist + 1;
    }

    // Cheap exact lower bound: a query letter that occurs nowhere in the inspected part of the
    // word must be substituted or deleted
    let word_letters = word_chars[..max_check_len]
        .iter()
        .fold(0u128, |set, &c| set | letter_bit(c));
    let missing = query_chars
        .iter()
        .filter(|&&c| word_letters & letter_bit(c) == 0)
        .count();
    if missing > max_dist {
        return max_dist + 1;
    }

    // Rows i-2, i-1 and i of the distance matrix, indexed by i % 3
    let mut rows = [[0u8; 34]; 3];
    for (j, cell) in rows[0].iter_mut().enumerate().take(max_check_len + 1) {
        *cell = j as u8;
    }
    let mut prev_row_min = 0u8;

    for i in 1..=q_len {
        let (cur, prev, prev2) = (i % 3, (i + 2) % 3, (i + 1) % 3);
        rows[cur][0] = i as u8;
        let mut row_min = rows[cur][0];

        for j in 1..=max_check_len {
            let cost = u8::from(query_chars[i - 1] != word_chars[j - 1]);
            let mut val = (rows[prev][j] + 1)
                .min(rows[cur][j - 1] + 1)
                .min(rows[prev][j - 1] + cost);

            // Damerau transposition
            if i > 1
                && j > 1
                && query_chars[i - 1] == word_chars[j - 2]
                && query_chars[i - 2] == word_chars[j - 1]
            {
                val = val.min(rows[prev2][j - 2] + 1);
            }

            rows[cur][j] = val;
            row_min = row_min.min(val);
        }

        // Every later cell is at least the minimum of the two rows above it, so once both rows
        // exceed max_dist the final answer must too.
        if usize::from(row_min) > max_dist && usize::from(prev_row_min) > max_dist {
            return max_dist + 1;
        }
        prev_row_min = row_min;
    }

    // Minimum distance among full word (if within max_check_len) and prefixes around q_len
    let min_k = q_len - 1;
    rows[q_len % 3]
        .get(min_k..=max_check_len)
        .and_then(|cells| cells.iter().min())
        .map_or(usize::MAX, |&d| usize::from(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prefix_suggestions() {
        let text = "program 1000\nprogress 800\nproject 900\nproblem 1500\ncompany 2000";
        let dict = Dictionary::from_frequency_text(text);

        let res = dict.suggest("pro", &Context::default(), 3);
        assert_eq!(res, vec!["problem", "program", "project"]);
    }

    #[test]
    fn test_capitalization_handling() {
        let text = "program 1000\nprogress 800\nproject 900";
        let dict = Dictionary::from_frequency_text(text);

        let res_cap = dict.suggest("Pro", &Context::default(), 2);
        assert_eq!(res_cap, vec!["Program", "Project"]);

        let res_upper = dict.suggest("PRO", &Context::default(), 2);
        assert_eq!(res_upper, vec!["PROGRAM", "PROJECT"]);
    }

    #[test]
    fn test_case_of_the_completion_follows_the_typed_segment() {
        assert_eq!(match_case("prog", "program", None), "program");
        assert_eq!(match_case("Prog", "program", None), "Program");
        assert_eq!(match_case("PROG", "program", None), "PROGRAM");
        // Inner capitals are a held Shift or an identifier's segment, never copied
        assert_eq!(match_case("THe", "they", None), "They");
        assert_eq!(match_case("proG", "program", None), "program");
        // One capital letter is a capitalized word, not an acronym
        assert_eq!(match_case("É", "émile", None), "Émile");
        assert_eq!(match_case("i", "i", None), "I");
        assert_eq!(match_case("i", "i'm", None), "I'm");
        // Apostrophes are not letters: an all-capitals contraction stays in capitals
        assert_eq!(match_case("DON'", "don't", None), "DON'T");
        assert_eq!(match_case("I'", "i'm", None), "I'm");
    }

    #[test]
    fn test_names_are_suggested_with_their_capitals() {
        let text = "london 900\nlook 800\nlot 700\nok 600\noften 500";
        let mut dict = Dictionary::from_frequency_text(text);
        dict.load_proper_nouns("London\nOK\nAhmed\niPhone\n");
        let ctx = Context::default();

        // A name is written with its capitals however it was typed
        assert_eq!(dict.suggest("lo", &ctx, 3), vec!["London", "look", "lot"]);
        assert_eq!(dict.suggest("Lo", &ctx, 3), vec!["London", "Look", "Lot"]);
        assert_eq!(dict.suggest("LO", &ctx, 3), vec!["LONDON", "LOOK", "LOT"]);
        assert_eq!(dict.suggest("o", &ctx, 2), vec!["OK", "often"]);
        // Names the frequency list lacks are known too, after its own words
        assert_eq!(dict.suggest("ah", &ctx, 3), vec!["Ahmed"]);
        assert_eq!(dict.suggest("iph", &ctx, 3), vec!["iPhone"]);
        assert_eq!(dict.suggest("Iph", &ctx, 3), vec!["iPhone"]);
        assert!(dict.is_known_word("ahmed"));
    }

    #[test]
    fn test_a_name_typed_in_lowercase_is_offered_capitalized() {
        let mut dict = Dictionary::from_frequency_text("london 900\nlondoner 100");
        dict.load_proper_nouns("London\n");
        let ctx = Context::default();
        assert_eq!(dict.suggest("london", &ctx, 3), vec!["London", "londoner"]);
        // Typed as it is written, the word itself is no suggestion
        assert_eq!(dict.suggest("London", &ctx, 3), vec!["Londoner"]);
        assert_eq!(dict.suggest("LONDON", &ctx, 3), vec!["LONDONER"]);
    }

    #[test]
    fn test_identifier_segments_keep_their_own_case() {
        let mut dict = Dictionary::from_frequency_text("london 900");
        dict.load_proper_nouns("London\n");
        // "get_lo": the identifier decides the case, not the name
        assert_eq!(
            dict.suggest_with("lo", &Context::default(), 3, false),
            vec!["london"]
        );
    }

    #[test]
    fn test_possessive_of_a_name_and_user_spellings() {
        let mut dict = Dictionary::from_frequency_text("london's 500\nmark 400\nabdulrahman 300");
        dict.load_proper_nouns("London\n");
        assert_eq!(
            dict.suggest("lond", &Context::default(), 1),
            vec!["London's"]
        );
        // A word list entry with capitals decides how a word is written; one in lowercase
        // leaves a name's capitals alone
        dict.set_spelling("Abdulrahman");
        assert_eq!(
            dict.suggest("abd", &Context::default(), 1),
            vec!["Abdulrahman"]
        );
        dict.set_spelling("london");
        assert_eq!(
            dict.suggest("lond", &Context::default(), 1),
            vec!["London's"]
        );
    }

    #[test]
    fn test_names_only_known_from_the_name_list_are_not_learned() {
        let mut dict = Dictionary::from_frequency_text("my 1000\nfriend 500\njohn 400");
        dict.load_proper_nouns("John\nAhmed\n");
        dict.record_user_bigram("friend", "ahmed");
        dict.record_user_bigram("friend", "john");
        assert_eq!(dict.user_bigrams_tsv(), "friend\tjohn\t1\n");
    }

    #[test]
    fn test_bigram_context_awareness() {
        let unigram_text = "morning 100\nman 200\nmusic 300\nmuch 400";
        let mut dict = Dictionary::from_frequency_text(unigram_text);

        // Bigram says: "good morning" has huge frequency
        let bigram_text = "good\tmorning\t1000000\ngood\tman\t500000";
        dict.load_bigrams_tsv(bigram_text);

        // Without context: "much" is top unigram
        let no_ctx = dict.suggest("m", &Context::default(), 3);
        assert_eq!(no_ctx[0], "much");

        // With "good" as context: "morning" is promoted to #1!
        let with_ctx = dict.suggest("m", &Context::new(Some("good".to_string()), None), 3);
        assert_eq!(with_ctx[0], "morning");
        assert_eq!(with_ctx[1], "man");
    }

    /// "must" is what follows "in" according to the pairs, and overwhelmingly so.
    /// "of in morning" is what the triples say, and it has to win anyway.
    fn trigram_dict() -> Dictionary {
        let unigrams = "morning 100\nmust 90\nmuch 400\nin 500";
        let mut dict = Dictionary::from_frequency_text(unigrams);
        dict.load_bigrams_tsv("in\tmust\t900000\nin\tmorning\t100");
        dict.load_trigrams_tsv("of\tin\tmorning\t100");
        dict.add_english_contractions();
        dict
    }

    #[test]
    fn test_trigram_overrides_a_stronger_bigram() {
        let dict = trigram_dict();
        let after_in = Context::new(Some("in".to_string()), None);
        let after_of_in = Context::new(Some("in".to_string()), Some("of".to_string()));

        // Without the word before "in", the pairs decide and "must" wins
        assert_eq!(dict.suggest("m", &after_in, 3)[0], "must");
        // With it, the triple decides
        assert_eq!(dict.suggest("m", &after_of_in, 3)[0], "morning");
    }

    #[test]
    fn test_next_word_is_predicted_from_the_context_alone() {
        let mut dict = trigram_dict();
        let after_in = Context::new(Some("in".to_string()), None);
        let after_of_in = Context::new(Some("in".to_string()), Some("of".to_string()));

        assert_eq!(dict.predict_next(&after_in, 3), vec!["must", "morning"]);
        assert_eq!(dict.predict_next(&after_of_in, 1), vec!["morning"]);
        // A learned phrase comes first, as it does with a prefix
        dict.record_user_bigram("in", "much");
        assert_eq!(dict.predict_next(&after_in, 1), vec!["much"]);

        // Nothing to go on: no word before the caret, or one no table knows. The most
        // frequent words of English are not offered as a guess.
        assert!(dict.predict_next(&Context::default(), 3).is_empty());
        let unknown = Context::new(Some("much".to_string()), None);
        assert!(dict.predict_next(&unknown, 3).is_empty());
    }

    #[test]
    fn test_predictions_have_weights_of_their_own() {
        let mut dict = trigram_dict();
        let after_of_in = Context::new(Some("in".to_string()), Some("of".to_string()));
        // Without the trigram in the prediction weights the pairs decide; the weights for
        // a typed prefix are left alone either way
        dict.set_ranking(Ranking {
            prediction_trigram: 0.0,
            ..Ranking::default()
        });
        assert_eq!(dict.predict_next(&after_of_in, 1), vec!["must"]);
        assert_eq!(dict.suggest("m", &after_of_in, 1), vec!["morning"]);

        dict.set_ranking(Ranking::default());
        assert_eq!(dict.predict_next(&after_of_in, 1), vec!["morning"]);
    }

    #[test]
    fn test_predictions_keep_names_and_hide_offensive_words() {
        let mut dict = Dictionary::from_frequency_text("in 500\nlondon 100\ndamn 90\ni 800");
        dict.load_bigrams_tsv("in\tlondon\t50\nin\tdamn\t40\nand\ti\t30");
        dict.load_proper_nouns("London");
        dict.load_blocked_words("damn");
        let after_in = Context::new(Some("in".to_string()), None);
        assert_eq!(dict.predict_next(&after_in, 3), vec!["London"]);
        let after_and = Context::new(Some("and".to_string()), None);
        assert_eq!(dict.predict_next(&after_and, 3), vec!["I"]);
    }

    #[test]
    fn test_trigram_survives_contraction_rekeying() {
        // The triple is stored under the apostrophe-less spelling, like the pairs
        let unigrams = "know 900\nnow 800\nnot 700";
        let mut dict = Dictionary::from_frequency_text(unigrams);
        dict.load_bigrams_tsv("you\tdont\t50");
        dict.load_trigrams_tsv("you\tdont\tknow\t40");
        dict.add_english_contractions();

        // "you don't know" has to be found through "you don't"
        let ctx = Context::new(Some("don't".to_string()), Some("you".to_string()));
        assert_eq!(dict.suggest("k", &ctx, 1), vec!["know"]);
    }

    #[test]
    fn test_rekey_keeps_both_spellings_of_a_context() {
        // The table holds "dont" and "don't" side by side, which happens when the corpus
        // kept some apostrophes. Merging one onto the other must not drop the followers the
        // other one already had.
        let unigrams = "know 900\nnow 800\nnot 700";
        let mut dict = Dictionary::from_frequency_text(unigrams);
        dict.load_bigrams_tsv("you\tdont\t50\nyou\tdon't\t30");
        dict.load_trigrams_tsv("you\tdont\tknow\t40\nyou\tdon't\tknow\t10\nyou\tdon't\tnot\t20");
        dict.add_english_contractions();

        let ctx = Context::new(Some("don't".to_string()), Some("you".to_string()));
        assert_eq!(dict.suggest("k", &ctx, 1), vec!["know"]);
        // The follower that only existed under "don't" is still reachable
        assert_eq!(dict.suggest("n", &ctx, 1), vec!["not"]);

        assert_eq!(dict.bigrams["you"], vec![("don't".to_string(), 80)]);
        let key = ("you".to_string(), "don't".to_string());
        assert_eq!(
            dict.trigrams[&key],
            vec![("know".to_string(), 50), ("not".to_string(), 20)]
        );
        // "dont" is merged away, so no lookup can ask for a triple that no longer exists
        assert!(!dict.bigrams.contains_key("dont"));
        assert!(
            !dict
                .trigrams
                .contains_key(&("you".to_string(), "dont".to_string()))
        );
        // Totals have to match what the merged lists actually hold
        assert_eq!(dict.bigram_totals["you"], 80);
        assert_eq!(dict.trigram_totals[&key], 70);
    }

    #[test]
    fn test_trigram_weight_decides_between_the_orders() {
        let mut dict = trigram_dict();
        // Only meaningful with both words of context: the trigram order exists
        // exactly when there is something before the previous word
        let ctx = Context::new(Some("in".to_string()), Some("of".to_string()));

        // Taking the trigram out of the estimate hands the decision back to the pairs
        dict.set_ranking(Ranking {
            trigram: 0.0,
            ..Ranking::default()
        });
        assert_eq!(dict.suggest("m", &ctx, 1), vec!["must"]);

        dict.set_ranking(Ranking::default());
        assert_eq!(dict.suggest("m", &ctx, 1), vec!["morning"]);
    }

    #[test]
    fn test_learned_phrase_outranks_a_stronger_pair() {
        let dict = trigram_dict();
        let ctx = Context::new(Some("in".to_string()), None);
        assert_eq!(dict.suggest("m", &ctx, 1), vec!["must"]);

        // One accepted suggestion outweighs the corpus
        let mut dict = dict;
        dict.record_user_bigram("in", "morning");
        assert_eq!(dict.suggest("m", &ctx, 1), vec!["morning"]);
    }

    #[test]
    fn test_user_learned_bigrams() {
        let text = "server 500\nservice 200\nmy 1000";
        let mut dict = Dictionary::from_frequency_text(text);
        assert_eq!(
            dict.suggest("s", &Context::new(Some("my".to_string()), None), 2)[0],
            "server"
        );

        // User picks "service" after "my": it now comes first in that context
        dict.record_user_bigram("my", "service");
        assert_eq!(
            dict.suggest("s", &Context::new(Some("my".to_string()), None), 2)[0],
            "service"
        );
    }

    #[test]
    fn test_only_known_words_are_learned() {
        let text = "server 500\nservice 200\nmy 1000";
        let mut dict = Dictionary::from_frequency_text(text);

        // Names, codes and passphrase words are never remembered
        dict.record_user_bigram("hunter2x", "service");
        dict.record_user_bigram("my", "zqxjk");
        assert!(dict.user_bigrams_tsv().is_empty());

        dict.record_user_bigram("my", "service");
        assert_eq!(dict.user_bigrams_tsv(), "my\tservice\t1\n");
    }

    #[test]
    fn test_learned_file_rejects_control_characters() {
        let dir = std::env::temp_dir().join(format!("typesuggest_learned_{}", std::process::id()));
        let path = dir.join("user_bigrams.tsv");
        write_user_bigrams_file(
            &path,
            "my\tservice\t3\nmy\tse\u{1b}[2J\t9\nevil\trm\r\t9\nok\tbad\tNaN\n",
        );
        let mut dict = Dictionary::new();
        dict.load_user_bigrams_file(&path);
        let tsv = dict.user_bigrams_tsv();
        let mut lines: Vec<&str> = tsv.lines().collect();
        lines.sort_unstable();
        // The escape sequence line is dropped; the stray \r is trimmed off as whitespace
        assert_eq!(lines, ["evil\trm\t9", "my\tservice\t3"]);
        assert!(
            !tsv.chars()
                .any(|c| c.is_control() && c != '\t' && c != '\n')
        );

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!path.with_extension("tsv.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A miniature of the embedded data: split contractions, junk entries, apostrophe-less forms
    fn split_contraction_dict() -> Dictionary {
        let words = "you 5000\ndo 3000\ndon 2500\ndidn 900\ndone 800\ndont 40\nit 4000\nis 3500\n\
                     't 3400\n'm 2000\ndon`t 30\ni- 20\nmr. 15\ngood-bye 10\nknow 1500";
        let mut dict = Dictionary::from_frequency_text(words);
        dict.load_bigrams_tsv("you\tdo\t100\nyou\tdont\t5\nyou\tdecide\t20\ndont\tknow\t50");
        dict.add_english_contractions();
        dict
    }

    #[test]
    fn test_contractions_replace_split_halves() {
        let dict = split_contraction_dict();
        assert_eq!(dict.suggest("don", &Context::default(), 3)[0], "don't");
        assert_eq!(dict.suggest("don'", &Context::default(), 1), vec!["don't"]);
        assert_eq!(dict.suggest("didn", &Context::default(), 1), vec!["didn't"]);
        assert!(!dict.is_known_word("didn") && !dict.is_known_word("dont"));
        // "don" stays, but only as a rare word
        assert!(dict.is_known_word("don"));
        assert_eq!(dict.suggest("Don", &Context::default(), 1), vec!["Don't"]);
    }

    #[test]
    fn test_contraction_casing_and_curly_apostrophe() {
        let dict = split_contraction_dict();
        assert_eq!(dict.suggest("i'", &Context::default(), 1), vec!["I'm"]);
        assert_eq!(dict.suggest("I'", &Context::default(), 1), vec!["I'm"]);
        assert_eq!(
            dict.suggest("don\u{2019}", &Context::default(), 1),
            vec!["don't"]
        );
    }

    #[test]
    fn test_junk_entries_are_dropped() {
        let dict = split_contraction_dict();
        assert!(dict.is_known_word("good-bye"));
        for junk in ["don`t", "i-", "mr.", "'t"] {
            assert!(!dict.is_known_word(junk), "{junk}");
        }
        assert!(is_dictionary_word("o'clock") && is_dictionary_word("mm-hmm"));
        for junk in ["don`t", "i-", "-ish", "a--b", "x'", "mp3", "a"] {
            assert!(!is_dictionary_word(junk), "{junk}");
        }
    }

    #[test]
    fn test_bigrams_follow_contractions() {
        let dict = split_contraction_dict();
        // "you dont" is rare in the bigram data, but scaled to the contraction's real frequency
        assert_eq!(
            dict.suggest("d", &Context::new(Some("you".to_string()), None), 3)[0],
            "don't"
        );
        assert_eq!(
            dict.suggest("k", &Context::new(Some("don't".to_string()), None), 1),
            vec!["know"]
        );
    }

    #[test]
    fn test_native_contractions_are_not_inflated() {
        // Bigram data that keeps apostrophes: a stray "dont" typo must not outrank real pairs
        let mut dict = Dictionary::from_frequency_text("you 5000\ndo 3000\ndont 40\nknow 900");
        dict.load_bigrams_tsv("you\tdo\t100\nyou\tdon't\t60\nyou\tdont\t1\nyou\tdecide\t20");
        dict.add_english_contractions();
        assert_eq!(
            dict.suggest("d", &Context::new(Some("you".to_string()), None), 3),
            vec!["do", "don't", "decide"]
        );
    }

    #[test]
    fn test_learning_toggle() {
        let text = "server 500\nservice 200\nmy 1000";
        let mut dict = Dictionary::from_frequency_text(text);

        // Disable learning
        dict.set_learning(false);
        assert!(!dict.is_learning_enabled());

        // Attempting to record should do nothing
        dict.record_user_bigram("my", "service");

        // "server" has higher unigram frequency, so it stays #1
        let res = dict.suggest("s", &Context::new(Some("my".to_string()), None), 2);
        assert_eq!(res[0], "server");

        // Re-enable learning
        dict.set_learning(true);
        dict.record_user_bigram("my", "service");
        let res = dict.suggest("s", &Context::new(Some("my".to_string()), None), 2);
        assert_eq!(res[0], "service");
    }

    #[test]
    fn test_similar_words_fallback_on_typos() {
        let text = "extension 5000\ndefinitely 4000\nthe 10000\nreceived 3000\ncomputer 2000";
        let dict = Dictionary::from_frequency_text(text);

        // 1. "exteon" (missing letters / typo) -> suggests "extension"
        let res_exteon = dict.suggest("exteon", &Context::default(), 1);
        assert_eq!(res_exteon, vec!["extension"]);

        // 2. "definately" ('a' instead of 'i') -> suggests "definitely"
        let res_def = dict.suggest("definately", &Context::default(), 1);
        assert_eq!(res_def, vec!["definitely"]);

        // 3. "teh" (swapped adjacent letters) -> suggests "the"
        let res_teh = dict.suggest("teh", &Context::default(), 1);
        assert_eq!(res_teh, vec!["the"]);

        // 4. "recieved" (swapped 'e' and 'i') -> suggests "received"
        let res_rec = dict.suggest("recieved", &Context::default(), 1);
        assert_eq!(res_rec, vec!["received"]);

        // 5. "comuter" (omitted 'p') -> suggests "computer"
        let res_com = dict.suggest("comuter", &Context::default(), 1);
        assert_eq!(res_com, vec!["computer"]);

        // 6. Capitalization preservation on typo corrections:
        let res_cap = dict.suggest("Exteon", &Context::default(), 1);
        assert_eq!(res_cap, vec!["Extension"]);

        let res_all_caps = dict.suggest("TEH", &Context::default(), 1);
        assert_eq!(res_all_caps, vec!["THE"]);
    }

    #[test]
    fn test_typo_beats_a_rare_literal_completion() {
        let dict = Dictionary::embedded();
        let ctx = Context::default();
        // "teh" literally starts "Tehran", but "the" is vastly likelier
        assert_eq!(dict.suggest("teh", &ctx, 3)[0], "the");
        assert_eq!(dict.suggest("exmap", &ctx, 3)[0], "example");
        assert_eq!(dict.suggest("definately", &ctx, 3)[0], "definitely");
    }

    #[test]
    fn test_typo_never_hijacks_a_real_prefix() {
        let dict = Dictionary::embedded();
        let ctx = Context::default();
        for typed in ["lim", "comm", "dom", "colu", "nat", "exampl", "kafk"] {
            let got = dict.suggest(typed, &ctx, 3);
            assert!(
                got.first()
                    .is_some_and(|w| w.to_lowercase().starts_with(typed)),
                "{typed} -> {got:?}"
            );
        }
    }

    #[test]
    fn test_typo_correction_is_off_inside_identifiers() {
        let dict = Dictionary::embedded();
        assert!(
            dict.suggest_with("teh", &Context::default(), 3, false)[0]
                .to_lowercase()
                .starts_with("teh")
        );
    }

    #[test]
    fn test_context_breaks_a_tie_between_corrections() {
        let dict = Dictionary::embedded();
        let ctx = Context::new(Some("forward".into()), Some("looking".into()));
        assert_eq!(dict.suggest("tp", &ctx, 3)[0], "to");
    }

    #[test]
    fn test_offensive_words_are_filtered() {
        let text = "shirt 900\nshit 5000\nshitty 800\nshine 700\ncocktail 600\ncock 650";
        let mut dict = Dictionary::from_frequency_text(text);
        dict.load_blocked_words("# comment\nshit\nshitty\ncock\n");
        let ctx = Context::default();
        assert_eq!(dict.suggest("sh", &ctx, 5), vec!["shirt", "shine"]);
        // Whole words only, and possessives follow their word
        assert_eq!(dict.suggest("coc", &ctx, 5), vec!["cocktail"]);
        assert!(dict.is_blocked("shit's"));
        // Typo fallback: "shitt" is closest to the blocked words
        assert!(
            dict.suggest("shitt", &ctx, 5)
                .iter()
                .all(|w| !dict.is_blocked(w))
        );

        dict.set_filter_offensive(false);
        assert_eq!(dict.suggest("sh", &ctx, 2), vec!["shit", "shirt"]);

        // A word the user listed in words.txt is suggested anyway
        dict.set_filter_offensive(true);
        dict.allow_word("Shit");
        assert_eq!(dict.suggest("sh", &ctx, 1), vec!["shit"]);
    }

    #[test]
    fn test_embedded_blocklist_covers_the_vocabulary() {
        let dict = Dictionary::embedded();
        let ctx = Context::default();
        for prefix in ["fu", "fuc", "sh", "bi", "nig", "fag", "cun"] {
            let shown = dict.suggest(prefix, &ctx, 5);
            assert!(
                shown.iter().all(|w| !dict.is_blocked(&w.to_lowercase())),
                "{prefix:?} -> {shown:?}"
            );
        }
        assert!(dict.is_blocked("fucking"));
        assert!(!dict.is_blocked("assume"));
        assert!(!dict.is_blocked("cocktail"));
    }

    #[test]
    fn test_typo_correction_toggle() {
        let text = "extension 5000\nthe 10000\ntheme 900";
        let mut dict = Dictionary::from_frequency_text(text);
        assert_eq!(dict.suggest("teh", &Context::default(), 1), vec!["the"]);

        dict.set_typo_correction(false);
        assert!(dict.suggest("teh", &Context::default(), 3).is_empty());
        assert!(dict.suggest("exteon", &Context::default(), 3).is_empty());
        // Prefix completion is unaffected
        assert_eq!(
            dict.suggest("th", &Context::default(), 2),
            vec!["the", "theme"]
        );

        dict.set_typo_correction(true);
        assert_eq!(
            dict.suggest("exteon", &Context::default(), 1),
            vec!["extension"]
        );
    }

    #[test]
    fn test_min_prefix_or_word_distance_measurements() {
        let q1: Vec<char> = "teh".chars().collect();
        let w1: Vec<char> = "the".chars().collect();
        assert_eq!(min_prefix_or_word_distance(&q1, &w1, 2), 1);

        let q2: Vec<char> = "exteon".chars().collect();
        let w2: Vec<char> = "extension".chars().collect();
        assert_eq!(min_prefix_or_word_distance(&q2, &w2, 2), 1);

        let q3: Vec<char> = "definately".chars().collect();
        let w3: Vec<char> = "definitely".chars().collect();
        assert_eq!(min_prefix_or_word_distance(&q3, &w3, 2), 1);
    }

    /// The straightforward full-matrix version the optimized function must agree with
    #[allow(clippy::needless_range_loop)]
    fn reference_distance(q: &[char], w: &[char], max_dist: usize) -> usize {
        if q.is_empty() {
            return w.len();
        }
        if w.is_empty() {
            return q.len();
        }
        let max_check_len = (q.len() + 3).min(w.len());
        if max_check_len > 32 || q.len() > 32 {
            return max_dist + 1;
        }
        let mut d = [[0usize; 34]; 34];
        for (i, row) in d.iter_mut().enumerate().take(q.len() + 1) {
            row[0] = i;
        }
        for j in 0..=max_check_len {
            d[0][j] = j;
        }
        for i in 1..=q.len() {
            for j in 1..=max_check_len {
                let cost = usize::from(q[i - 1] != w[j - 1]);
                let mut val = (d[i - 1][j] + 1)
                    .min(d[i][j - 1] + 1)
                    .min(d[i - 1][j - 1] + cost);
                if i > 1 && j > 1 && q[i - 1] == w[j - 2] && q[i - 2] == w[j - 1] {
                    val = val.min(d[i - 2][j - 2] + 1);
                }
                d[i][j] = val;
            }
        }
        (q.len() - 1..=max_check_len)
            .map(|k| d[q.len()][k])
            .min()
            .unwrap_or(usize::MAX)
    }

    #[test]
    fn test_distance_matches_reference_on_real_vocabulary() {
        let vocab: Vec<Vec<char>> = include_str!("../data/en_50k.txt")
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .take(4000)
            .map(|w| w.chars().collect())
            .collect();
        let queries = [
            "teh",
            "recieve",
            "definately",
            "exteon",
            "comuter",
            "xqzt",
            "ab",
            "hel",
            "progr",
            "acommodate",
            "wierd",
            "thier",
            "seperate",
            "occured",
            "untill",
            "becuase",
            "fr",
            "qwertyuiop",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "naïve",
            "zz",
        ];
        for q in queries {
            let q: Vec<char> = q.chars().collect();
            for w in &vocab {
                for max_dist in [1, 2] {
                    let fast = min_prefix_or_word_distance(&q, w, max_dist);
                    let slow = reference_distance(&q, w, max_dist);
                    if slow <= max_dist {
                        assert_eq!(fast, slow, "{q:?} vs {w:?}");
                    } else {
                        assert!(fast > max_dist, "{q:?} vs {w:?}: {fast} <= {max_dist}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod typo_tests {
    use super::*;
    use std::sync::OnceLock;

    fn embedded() -> &'static Dictionary {
        static DICT: OnceLock<Dictionary> = OnceLock::new();
        DICT.get_or_init(Dictionary::embedded)
    }

    #[test]
    fn a_plausible_correction_shows_after_the_literal_completion() {
        let dict = embedded();
        // "embarass" literally completes to "embarassing"; the right word is offered beside it
        let got = dict.suggest("embarass", &Context::default(), 3);
        assert_eq!(got[0], "embarassing", "{got:?}");
        assert!(got[1..].contains(&"embarrassing".to_string()), "{got:?}");
        // "wich": the literal reading (Wichita) keeps slot 1, "with" gets a slot after it
        let got = dict.suggest("wich", &Context::default(), 3);
        assert_eq!(got[0], "Wichita", "{got:?}");
        assert!(got[1..].contains(&"with".to_string()), "{got:?}");
    }

    #[test]
    fn show_corrections_off_keeps_only_corrections_that_win() {
        let mut dict = Dictionary::embedded();
        dict.set_show_corrections(false);
        let got = dict.suggest("wich", &Context::default(), 3);
        assert_eq!(got[0], "Wichita", "{got:?}");
        assert!(!got.contains(&"with".to_string()), "{got:?}");
        // A correction that clearly beats the literal reading still goes first
        assert_eq!(dict.suggest("teh", &Context::default(), 3)[0], "the");
    }

    #[test]
    fn a_strong_correction_goes_first() {
        let got = embedded().suggest("teh", &Context::default(), 3);
        assert_eq!(got[0], "the", "{got:?}");
    }

    #[test]
    fn a_capitalized_name_mid_sentence_is_not_corrected_away() {
        let dict = embedded();
        let ctx = Context::new(Some("with".into()), Some("lunch".into()));
        for name in ["London", "Alice", "Obama"] {
            let got = dict.suggest(name, &ctx, 3);
            for g in &got {
                assert!(
                    g.to_lowercase().starts_with(&name.to_lowercase()),
                    "{name} -> {got:?}"
                );
            }
        }
        let got = dict.suggest("Lond", &ctx, 3);
        assert_eq!(got[0], "London", "{got:?}");
    }

    #[test]
    fn a_word_from_the_user_dictionary_is_not_displaced() {
        let mut dict = Dictionary::embedded();
        // What main does for each line of words.txt
        dict.insert("zorbla", 50_000_000);
        dict.allow_word("zorbla");
        dict.set_spelling("Zorbla");
        dict.rebuild_caches();
        let ctx = Context::default();
        assert_eq!(dict.suggest("zorbl", &ctx, 3)[0], "Zorbla");
        let whole = dict.suggest("Zorbla", &ctx, 3);
        assert!(
            whole.iter().all(|w| w.to_lowercase().starts_with("zorbla")),
            "{whole:?}"
        );
        // And a slip in it is pulled back to it
        assert!(
            dict.suggest("zorbal", &ctx, 3)
                .contains(&"Zorbla".to_string())
        );
    }

    #[test]
    fn odd_input_does_not_panic() {
        let dict = embedded();
        let ctx = Context::default();
        for typed in [
            "caf\u{e9}",
            "na\u{ef}ve",
            "\u{4f60}\u{597d}",
            "\u{1f600}x",
            "stra\u{df}e",
            "\u{130}stanbul",
            "ab\u{301}c",
            "'",
            "--",
            "9x",
        ] {
            let _ = dict.suggest(typed, &ctx, 3);
        }
    }

    #[test]
    fn long_typed_text_is_safe_and_fast() {
        let dict = embedded();
        let ctx = Context::default();
        for len in [31usize, 32, 33, 40, 64, 500] {
            let typed = "supercalifragilistic".repeat(len / 20 + 1)[..len].to_string();
            let start = std::time::Instant::now();
            let _ = dict.suggest(&typed, &ctx, 3);
            let _ = dict.suggest(&format!("{}x", &typed[..len - 1]), &ctx, 3);
            let took = start.elapsed();
            assert!(took.as_millis() < 250, "{len} chars took {took:?}");
        }
    }

    /// A fixed slice of the eval set: typos land on the right word, and correct input is left alone
    #[test]
    fn typo_eval_subset_meets_its_floor() {
        let dict = embedded();
        let ctx = Context::default();
        let (mut n, mut top1, mut top3) = (0, 0, 0);
        for line in include_str!("../data/typo_eval.tsv").lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if line.starts_with('#') || f.len() < 3 || f[2] != "w" {
                continue;
            }
            let got: Vec<String> = dict
                .suggest(f[0], &ctx, 3)
                .iter()
                .map(|w| w.to_lowercase())
                .collect();
            n += 1;
            top1 += (got.first().map(String::as_str) == Some(f[1])) as usize;
            top3 += got.iter().any(|w| w == f[1]) as usize;
        }
        assert!(n >= 200, "{n}");
        assert!(top1 * 100 >= n * 80, "top-1 {top1}/{n}");
        assert!(top3 * 100 >= n * 90, "top-3 {top3}/{n}");

        // The 600 most common words and a prefix of each: whatever the literal reading put
        // first still comes first
        let mut off = Dictionary::embedded();
        off.set_typo_correction(false);
        let vocab: Vec<&str> = include_str!("../data/en_50k.txt")
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .take(600)
            .filter(|w| w.len() >= 3 && w.chars().all(|c| c.is_ascii_lowercase()))
            .collect();
        for w in vocab {
            for typed in [w, &w[..w.len() - 1]] {
                if typed.len() < 3 {
                    continue;
                }
                let base = off.suggest(typed, &ctx, 3);
                let got = dict.suggest(typed, &ctx, 3);
                assert_eq!(base.first(), got.first(), "{typed}: {base:?} -> {got:?}");
            }
        }
    }
}
