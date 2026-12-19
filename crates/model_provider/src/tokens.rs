//! Local text tokenisation and protocol-specific framing for known chat models.

use crate::provider::{OpenAiProvider, Provider};
use base64::prelude::*;
use std::sync::LazyLock;
use tiktoken::CoreBPE;

// OpenAI tiktoken 0.14.0, tiktoken_ext/openai_public.py, o200k_base().
// https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken
const VOCABULARY: &str = include_str!("../data/o200k_base.tiktoken");
const PATTERN: &str = concat!(
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?|",
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?|",
    r"\p{N}{1,3}|",
    r" ?[^\s\p{L}\p{N}]+[\r\n/]*|",
    r"\s*[\r\n]+|",
    r"\s+(?!\S)|",
    r"\s+",
);

static O200K_BASE: LazyLock<CoreBPE> = LazyLock::new(|| {
    let ranks = VOCABULARY.lines().map(|line| {
        let (bytes, rank) = line.split_once(' ').expect("embedded token and rank");
        (
            BASE64_STANDARD.decode(bytes).expect("embedded token bytes"),
            rank.parse().expect("embedded token rank"),
        )
    });
    let special = [
        ("<|endoftext|>".to_owned(), 199999),
        ("<|endofprompt|>".to_owned(), 200018),
    ];
    // Upstream 0.14.0 requires a third generic parameter with no argument.
    CoreBPE::new::<_, _, [(String, (u32, u32)); 0]>(ranks, special, PATTERN)
        .expect("valid embedded o200k_base encoding")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatTokenizer {
    Gpt54Mini,
}

impl Provider {
    /// A compatible proxy or an Ollama tag alone cannot establish the vocabulary
    /// and chat template used by the serving model.
    pub fn chat_tokenizer(&self, model: &str) -> Option<ChatTokenizer> {
        match self {
            Self::OpenAi(settings)
                if settings.base_url.trim_end_matches('/')
                    == OpenAiProvider::default().base_url
                    && matches!(model, "gpt-5.4-mini" | "gpt-5.4-mini-2026-03-17") =>
            {
                Some(ChatTokenizer::Gpt54Mini)
            }
            _ => None,
        }
    }
}

impl ChatTokenizer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Gpt54Mini => "o200k_base_gpt_5_4_mini_chat",
        }
    }

    pub fn version(self) -> u32 {
        1
    }

    /// Count ordinary text. Special-token spellings in user input are literal.
    pub fn count_text(self, text: &str) -> u64 {
        match self {
            Self::Gpt54Mini => O200K_BASE.encode_ordinary(text).len() as u64,
        }
    }

    pub fn estimate_message(self, text: &str) -> u64 {
        // Empirical framing for text-only Chat Completions. The measured
        // two-message baseline and each user/assistant pair add ten tokens.
        match self {
            Self::Gpt54Mini => self.count_text(text).saturating_add(5),
        }
    }

    /// Upper bound for buffering text before counting across fragment boundaries.
    pub fn max_bytes_per_token(self) -> u64 {
        match self {
            Self::Gpt54Mini => 128,
        }
    }
}

/// Cumulative provider output before middleware. Reasoning and visible text
/// are separate streams, so a token cannot span the two channels.
pub struct OutputEstimate {
    tokenizer: Option<ChatTokenizer>,
    text: Channel,
    reasoning: Channel,
}

impl OutputEstimate {
    pub fn new(tokenizer: Option<ChatTokenizer>) -> Self {
        Self {
            tokenizer,
            text: Channel::default(),
            reasoning: Channel::default(),
        }
    }

    pub fn push_text(&mut self, delta: &str) {
        self.text.push(self.tokenizer, delta);
    }

    pub fn push_reasoning(&mut self, delta: &str) {
        self.reasoning.push(self.tokenizer, delta);
    }

    /// Recount the unfinished pieces only when a durable checkpoint is needed.
    pub fn tokens(&self) -> u64 {
        self.text
            .tokens(self.tokenizer)
            .saturating_add(self.reasoning.tokens(self.tokenizer))
    }
}

#[derive(Default)]
struct Channel {
    settled: u64,
    pending: String,
}

impl Channel {
    fn push(&mut self, tokenizer: Option<ChatTokenizer>, delta: &str) {
        let Some(tokenizer) = tokenizer else {
            self.settled = self.settled.saturating_add(delta.len() as u64);
            return;
        };
        let start = self.pending.len().saturating_sub(2);
        self.pending.push_str(delta);
        // In o200k_base a single space between ASCII letters starts the
        // next regex piece. Later deltas cannot affect the preceding word.
        // Check only newly completed triples, including across fragments.
        let boundary = match tokenizer {
            ChatTokenizer::Gpt54Mini => {
                self.pending.as_bytes()[start..].windows(3).rposition(|w| {
                    w[0].is_ascii_alphabetic() && w[1] == b' ' && w[2].is_ascii_alphabetic()
                })
            }
        };
        if let Some(index) = boundary {
            let end = start + index + 1;
            self.settled = self
                .settled
                .saturating_add(tokenizer.count_text(&self.pending[..end]));
            self.pending.drain(..end);
        }
    }

    fn tokens(&self, tokenizer: Option<ChatTokenizer>) -> u64 {
        self.settled
            .saturating_add(tokenizer.map_or(0, |t| t.count_text(&self.pending)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_vocabulary_matches_openai_checksum() {
        use sha2::{Digest, Sha256};
        use std::fmt::Write;
        let mut checksum = String::new();
        for byte in Sha256::digest(VOCABULARY.as_bytes()) {
            write!(checksum, "{byte:02x}").unwrap();
        }
        assert_eq!(
            checksum,
            "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d"
        );
    }

    #[test]
    fn counts_match_tiktoken_ordinary_text() {
        // Reference counts from Python tiktoken 0.14.0, o200k_base.encode_ordinary.
        let tokenizer = ChatTokenizer::Gpt54Mini;
        for (text, expected) in [
            ("", 0),
            ("Hello, world!", 4),
            ("你好，世界！", 4),
            ("Hello 🦫 café", 5),
            ("お誕生日おめでとう", 8),
            ("fn main() { println!(\"hello\"); }", 9),
            ("<|endoftext|>", 7),
            ("2 + 2 = 4", 7),
            ("OK", 1),
        ] {
            assert_eq!(tokenizer.count_text(text), expected, "{text}");
        }
        assert_eq!(tokenizer.count_text(&"a".repeat(1024)), 128);
    }

    #[test]
    fn requires_a_known_endpoint_and_model_identity() {
        let openai = Provider::OpenAi(Default::default());
        assert_eq!(
            openai.chat_tokenizer("gpt-5.4-mini-2026-03-17"),
            Some(ChatTokenizer::Gpt54Mini)
        );
        assert_eq!(openai.chat_tokenizer("gpt-5.4-mini-custom"), None);
        assert_eq!(
            Provider::Ollama(Default::default()).chat_tokenizer("gpt-5.4-mini"),
            None
        );
        let proxy = Provider::OpenAi(OpenAiProvider {
            base_url: "https://example.org/v1".into(),
            ..Default::default()
        });
        assert_eq!(proxy.chat_tokenizer("gpt-5.4-mini"), None);
    }

    #[test]
    fn stream_checkpoints_match_whole_channels_across_fragment_boundaries() {
        let tokenizer = ChatTokenizer::Gpt54Mini;
        let mut estimate = OutputEstimate::new(Some(tokenizer));
        let mut fallback = OutputEstimate::new(None);
        let mut text = String::new();
        let mut reasoning = String::new();
        for ch in "Hello world! I'm testing 123456. 🦫 café 你好 a b c
fn main() {}"
            .chars()
        {
            let delta = ch.to_string();
            text.push(ch);
            estimate.push_text(&delta);
            fallback.push_text(&delta);
            if ch.is_ascii_alphabetic() {
                reasoning.push(ch);
                estimate.push_reasoning(&delta);
                fallback.push_reasoning(&delta);
            }
            assert_eq!(
                estimate.tokens(),
                tokenizer.count_text(&text) + tokenizer.count_text(&reasoning)
            );
            assert_eq!(fallback.tokens(), (text.len() + reasoning.len()) as u64);
        }
    }

    #[test]
    fn a_later_fragment_can_reduce_the_estimate() {
        let mut estimate = OutputEstimate::new(Some(ChatTokenizer::Gpt54Mini));
        estimate.push_text("aaaaaaa");
        let before = estimate.tokens();
        estimate.push_text("a");
        assert_eq!(estimate.tokens(), 1);
        assert!(estimate.tokens() < before);
    }
}
