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
    encoding(
        VOCABULARY,
        PATTERN,
        [
            ("<|endoftext|>".to_owned(), 199999),
            ("<|endofprompt|>".to_owned(), 200018),
        ],
    )
});

// Qwen/Qwen3-4B tokenizer.json (SHA-256 aeb13307a71acd8fe81861d94ad54ab689df773318809eed3cbe794b4492dae4).
// Convert each model.vocab key from GPT-2 byte alphabet to raw bytes and
// store its base64 form with the original rank. Ranks 256.. match the GGUF
// merge order. Ollama uses the raw input without Hugging Face NFC normalisation.
const QWEN_VOCABULARY: &str = include_str!("../data/qwen3.tiktoken");
static QWEN3: LazyLock<CoreBPE> = LazyLock::new(|| {
    encoding(
        QWEN_VOCABULARY,
        r"(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?\p{L}+|\p{N}| ?[^\s\p{L}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+(?!\S)|\s+",
        [
            ("<|endoftext|>".to_owned(), 151643),
            ("<|im_start|>".to_owned(), 151644),
            ("<|im_end|>".to_owned(), 151645),
            ("<|object_ref_start|>".to_owned(), 151646),
            ("<|object_ref_end|>".to_owned(), 151647),
            ("<|box_start|>".to_owned(), 151648),
            ("<|box_end|>".to_owned(), 151649),
            ("<|quad_start|>".to_owned(), 151650),
            ("<|quad_end|>".to_owned(), 151651),
            ("<|vision_start|>".to_owned(), 151652),
            ("<|vision_end|>".to_owned(), 151653),
            ("<|vision_pad|>".to_owned(), 151654),
            ("<|image_pad|>".to_owned(), 151655),
            ("<|video_pad|>".to_owned(), 151656),
            ("<tool_call>".to_owned(), 151657),
            ("</tool_call>".to_owned(), 151658),
            ("<|fim_prefix|>".to_owned(), 151659),
            ("<|fim_middle|>".to_owned(), 151660),
            ("<|fim_suffix|>".to_owned(), 151661),
            ("<|fim_pad|>".to_owned(), 151662),
            ("<|repo_name|>".to_owned(), 151663),
            ("<|file_sep|>".to_owned(), 151664),
            ("<tool_response>".to_owned(), 151665),
            ("</tool_response>".to_owned(), 151666),
            ("<think>".to_owned(), 151667),
            ("</think>".to_owned(), 151668),
        ],
    )
});

fn encoding(
    vocabulary: &str,
    pattern: &str,
    special: impl IntoIterator<Item = (String, u32)>,
) -> CoreBPE {
    let ranks = vocabulary.lines().map(|line| {
        let (bytes, rank) = line.split_once(' ').expect("embedded token and rank");
        (
            BASE64_STANDARD.decode(bytes).expect("embedded token bytes"),
            rank.parse().expect("embedded token rank"),
        )
    });
    // Upstream 0.14.0 requires a third generic parameter with no argument.
    CoreBPE::new::<_, _, [(String, (u32, u32)); 0]>(ranks, special, pattern)
        .expect("valid embedded BPE encoding")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatTokenizer {
    Gpt54Mini,
    Qwen3Ollama,
}

impl Provider {
    /// A compatible proxy or an Ollama tag alone cannot establish the vocabulary
    /// and chat template used by the serving model.
    pub fn chat_tokenizer(
        &self,
        model: &str,
        metadata: Option<&crate::metadata::ProviderMetadata>,
    ) -> Option<ChatTokenizer> {
        match self {
            Self::OpenAi(settings)
                if settings.base_url.trim_end_matches('/')
                    == OpenAiProvider::default().base_url
                    && matches!(model, "gpt-5.4-mini" | "gpt-5.4-mini-2026-03-17") =>
            {
                Some(ChatTokenizer::Gpt54Mini)
            }
            Self::Ollama(_) => metadata
                .filter(|m| m.model == model)
                .and_then(|m| m.tokenizer)
                .filter(|t| *t == ChatTokenizer::Qwen3Ollama),
            _ => None,
        }
    }
}

impl ChatTokenizer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Qwen3Ollama => "qwen3_ollama_chat",
            Self::Gpt54Mini => "o200k_base_gpt_5_4_mini_chat",
        }
    }

    pub fn version(self) -> u32 {
        1
    }

    /// Match each backend’s handling of model control tokens.
    pub fn count_text(self, text: &str) -> u64 {
        match self {
            Self::Qwen3Ollama => QWEN3.encode_with_special_tokens(text).len() as u64,
            Self::Gpt54Mini => O200K_BASE.encode_ordinary(text).len() as u64,
        }
    }

    /// The Qwen template opens the assistant response with
    /// `<|im_start|>assistant`, a newline, `<think>` and a newline.
    pub fn request_overhead(self) -> u64 {
        match self {
            Self::Gpt54Mini => 0,
            Self::Qwen3Ollama => 5,
        }
    }

    pub fn estimate_message(self, text: &str) -> u64 {
        // Five tokens per role in the verified Qwen template (start, role,
        // newline, end, newline). GPT-5.4 mini uses empirical chat framing.
        match self {
            Self::Gpt54Mini | Self::Qwen3Ollama => self.count_text(text).saturating_add(5),
        }
    }

    /// Upper bound for buffering text before counting across fragment boundaries.
    pub fn max_bytes_per_token(self) -> u64 {
        match self {
            Self::Gpt54Mini | Self::Qwen3Ollama => 128,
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
        // In both encodings a single space between ASCII letters starts the
        // next regex piece. Later deltas cannot affect the preceding word.
        // Check only newly completed triples, including across fragments.
        let boundary = match tokenizer {
            ChatTokenizer::Gpt54Mini | ChatTokenizer::Qwen3Ollama => {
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
    fn embedded_vocabularies_match_checksums() {
        for (data, expected) in [
            (
                VOCABULARY,
                "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d",
            ),
            (
                QWEN_VOCABULARY,
                "b2b1b8dfb5cc5f024bafc373121c6aba3f66f9a5a0269e243470a1de16a33186",
            ),
        ] {
            use sha2::{Digest, Sha256};
            use std::fmt::Write;
            let mut checksum = String::new();
            for byte in Sha256::digest(data.as_bytes()) {
                write!(checksum, "{byte:02x}").unwrap();
            }
            assert_eq!(checksum, expected);
        }
    }

    #[test]
    fn qwen3_matches_reference_and_local_ollama() {
        // Hugging Face tokenizers 0.22.2 with the GGUF's raw Unicode handling.
        let tokenizer = ChatTokenizer::Qwen3Ollama;
        for (text, count) in [
            ("你好，世界！", 4),
            ("Hello 🦫 café", 5),
            ("fn main() { println!(\"hello\"); }", 9),
            ("a123456789", 10),
            ("お誕生日おめでとう", 7),
            ("e\u{301}", 2),
            ("<think>", 1),
            ("<|im_end|>", 1),
        ] {
            assert_eq!(tokenizer.count_text(text), count, "{text}");
        }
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
            openai.chat_tokenizer("gpt-5.4-mini-2026-03-17", None),
            Some(ChatTokenizer::Gpt54Mini)
        );
        assert_eq!(openai.chat_tokenizer("gpt-5.4-mini-custom", None), None);
        assert_eq!(
            Provider::Ollama(Default::default()).chat_tokenizer("gpt-5.4-mini", None),
            None
        );
        let proxy = Provider::OpenAi(OpenAiProvider {
            base_url: "https://example.org/v1".into(),
            ..Default::default()
        });
        assert_eq!(proxy.chat_tokenizer("gpt-5.4-mini", None), None);
    }

    #[test]
    fn stream_checkpoints_match_whole_channels_across_fragment_boundaries() {
        for tokenizer in [ChatTokenizer::Gpt54Mini, ChatTokenizer::Qwen3Ollama] {
            let mut estimate = OutputEstimate::new(Some(tokenizer));
            let mut fallback = OutputEstimate::new(None);
            let mut text = String::new();
            let mut reasoning = String::new();
            for ch in "<think>Hello world! I'm testing 123456. 🦫 café 你好 a b c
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
