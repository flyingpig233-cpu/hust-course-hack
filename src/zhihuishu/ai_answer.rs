//! Answer exam questions with an OpenAI-compatible chat model (opt-in).
//!
//! The app calls this only after the user configured an endpoint and an API
//! key. Each question's stem and options are sent to that endpoint as they
//! appear on the paper, and nothing else: no name, no course, no other
//! answers.
//!
//! The model must name the options it chooses — by letter (`B`, `A、C`) or,
//! for a true/false question, as 对/错. A reply that names none of the
//! question's options, or more than a single-choice question allows, is "no
//! answer": it is never turned into a guess.

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{fmt, time::Duration};

use super::exam::ZhsExamQuestion;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const SYSTEM_PROMPT: &str = "你是答题助手。只输出答案本身，不要解释，不要重复题目。";
/// How much of a provider's error body reaches the user.
const ERROR_SNIPPET_CHARS: usize = 200;

/// An OpenAI-compatible chat endpoint and the credentials for it.
///
/// `Debug` hides the key: a config must be safe to log.
#[derive(Clone, PartialEq, Eq)]
pub struct AiAnswerConfig {
    /// API base without a trailing slash, e.g. `https://open.bigmodel.cn/api/paas/v4`.
    pub base_url: String,
    /// Model name the endpoint accepts, e.g. `glm-4-flash`.
    pub model: String,
    pub api_key: String,
}

impl fmt::Debug for AiAnswerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiAnswerConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &if self.api_key.is_empty() { "" } else { "***" })
            .finish()
    }
}

impl AiAnswerConfig {
    /// Validate what the user typed. A model running on this machine may be
    /// reached over plain http; everything else must be https, because the
    /// key travels in every request.
    pub fn new(base_url: &str, model: &str, api_key: &str) -> Result<Self> {
        let base_url = base_url.trim().trim_end_matches('/');
        let parsed =
            url::Url::parse(base_url).map_err(|_| anyhow!("大模型接口地址不是有效的 URL"))?;
        let loopback = matches!(
            parsed.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1" | "[0:0:0:0:0:0:0:1]")
        );
        match parsed.scheme() {
            "https" => {}
            "http" if loopback => {}
            _ => bail!("大模型接口地址必须以 https:// 开头（本机地址可以是 http://）"),
        }
        let model = model.trim();
        if model.is_empty() {
            bail!("请填写模型名");
        }
        let api_key = api_key.trim();
        if api_key.is_empty() {
            bail!("请填写 API Key");
        }
        Ok(Self {
            base_url: base_url.to_string(),
            model: model.to_string(),
            api_key: api_key.to_string(),
        })
    }
}

/// One model answer: the contents of the chosen options in option order, and
/// the reply it came from (for the user, never logged with the question).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiAnswer {
    pub contents: Vec<String>,
    pub reply: String,
}

/// Ask the model and map its reply onto the question's options.
///
/// `Ok(None)` means the model replied something that names no option of this
/// question: the caller treats the question as unanswered.
pub async fn answer_question(
    config: &AiAnswerConfig,
    question: &ZhsExamQuestion,
) -> Result<Option<AiAnswer>> {
    let reply = chat(config, &prompt(question)).await?;
    let contents = match_reply(&reply, question);
    Ok(contents.map(|contents| AiAnswer { contents, reply }))
}

/// The request for one question: its type, stem and options, then how to answer.
fn prompt(question: &ZhsExamQuestion) -> String {
    let mut lines = vec![format!(
        "【{}】{}",
        question.kind_name,
        super::exam::strip_html_tags(&question.stem)
    )];
    for (index, option) in question.options.iter().enumerate() {
        lines.push(format!(
            "{}. {}",
            option_letter(index),
            super::exam::strip_html_tags(&option.content)
        ));
    }
    lines.push(if is_true_false(question) {
        "这是判断题：只回答「对」或「错」，不要输出其他内容。".to_string()
    } else if question.is_multiple() {
        "这是多选题：输出所有正确选项的字母，多个字母用逗号分隔，例如 A,C；不要输出其他内容。"
            .to_string()
    } else {
        "这是单选题：只输出一个正确选项的字母；不要输出其他内容。".to_string()
    });
    lines.join("\n")
}

async fn chat(config: &AiAnswerConfig, prompt: &str) -> Result<String> {
    let http = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("无法创建大模型接口的 HTTP 客户端")?;
    let url = format!("{}/chat/completions", config.base_url);
    let body = json!({
        "model": config.model,
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": prompt},
        ],
        "temperature": 0.1,
        // An answer is a few letters; a longer reply is an explanation that
        // went wrong, and it must not cost more.
        "max_tokens": 128,
        "stream": false,
    });
    let response = http
        .post(&url)
        .bearer_auth(&config.api_key)
        .json(&body)
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("无法连接到大模型接口，请检查接口地址和网络")?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(reqwest::Error::without_url)
        .context("无法读取大模型接口的返回")?;
    if status != StatusCode::OK {
        bail!(
            "大模型接口返回 {}：{}",
            status.as_u16(),
            snippet(&redact(&text, &config.api_key))
        );
    }
    let value: Value = serde_json::from_str(text.trim()).with_context(|| {
        format!(
            "大模型接口的返回不是 JSON：{}",
            snippet(&redact(&text, &config.api_key))
        )
    })?;
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|content| !content.is_empty())
        .context("大模型接口没有返回回答内容")?;
    Ok(content.to_string())
}

fn snippet(text: &str) -> String {
    let text: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    text.chars().take(ERROR_SNIPPET_CHARS).collect()
}

/// Blank every occurrence of `secret` in `text`.
fn redact(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "***")
}

/// `A` for the first option, `B` for the second, …
fn option_letter(index: usize) -> char {
    char::from(b'A' + index.min(25) as u8)
}

/// `Some(true)` for the "true" side of a true/false question and `Some(false)`
/// for the "false" side of an option content, `None` for anything else.
fn judge_side(content: &str) -> Option<bool> {
    let text: String = content
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    let text = text.trim_matches(|ch: char| matches!(ch, '.' | '。' | '、' | '!'));
    judge_token_side(text)
}

fn judge_token_side(text: &str) -> Option<bool> {
    match text {
        "对" | "正确" | "√" | "✓" | "是" | "t" | "true" | "right" => Some(true),
        "错" | "错误" | "×" | "✗" | "否" | "f" | "false" | "wrong" => Some(false),
        _ => None,
    }
}

/// Remove punctuation that can cleanly surround a complete answer token.
/// Question marks are excluded because they can signal uncertainty.
fn trim_reply_punctuation(reply: &str) -> &str {
    reply.trim_matches(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '.' | '。'
                    | '!'
                    | '！'
                    | ','
                    | '，'
                    | '、'
                    | ';'
                    | '；'
                    | ':'
                    | '：'
                    | '('
                    | ')'
                    | '（'
                    | '）'
                    | '['
                    | ']'
                    | '【'
                    | '】'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '"'
                    | '\''
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
            )
    })
}

/// Parse a complete verdict token. The one supported label form is retained
/// for compatibility; surrounding prose and negated phrases are not answers.
fn judge_reply_side(normalized_reply: &str) -> Option<bool> {
    let mut token = trim_reply_punctuation(normalized_reply);
    if let Some(answer) = token.strip_prefix("正确答案:") {
        token = trim_reply_punctuation(answer);
    }
    // Keep the previously supported, complete sentence form while rejecting
    // arbitrary prose that merely contains a verdict word.
    if token == "该说法不正确" {
        return Some(false);
    }
    judge_token_side(&token.to_lowercase())
}

fn is_true_false(question: &ZhsExamQuestion) -> bool {
    question.options.len() == 2
        && matches!(
            (
                judge_side(&question.options[0].content),
                judge_side(&question.options[1].content),
            ),
            (Some(true), Some(false)) | (Some(false), Some(true))
        )
}

/// Map a model reply onto the question's options (in option order).
///
/// Only an unambiguous reply maps: the letters must name existing options, a
/// single-choice question takes exactly one, and a true/false question must
/// contain one complete verdict token (or one bare option letter).
pub fn match_reply(reply: &str, question: &ZhsExamQuestion) -> Option<Vec<String>> {
    if question.options.is_empty() {
        return None;
    }
    let reply = normalize_reply(reply);

    if is_true_false(question) {
        let content = if let Some(verdict) = judge_reply_side(&reply) {
            let option = question
                .options
                .iter()
                .find(|option| judge_side(&option.content) == Some(verdict))?;
            option.content.as_str()
        } else {
            // Preserve the supported letter-only form, but do not let text
            // containing a verdict plus an option letter fall through.
            let token = trim_reply_punctuation(&reply);
            if token.len() != 1 {
                return None;
            }
            let letter = token.chars().next()?.to_ascii_uppercase();
            if !matches!(letter, 'A' | 'B') {
                return None;
            }
            question.options[letter as usize - 'A' as usize]
                .content
                .as_str()
        };
        let content = content.trim();
        return (!content.is_empty()).then(|| vec![content.to_string()]);
    }

    // The model was told to answer with letters alone. A longer reply is a
    // discussion ("A is wrong, so not A"), and its letters mean nothing.
    if reply.trim().chars().count() > 10 {
        return None;
    }
    // A letter inside a word ("The", "Answer") names no option; a reply made
    // of letters alone (`AC`) names one with each of them.
    let chars: Vec<char> = reply.chars().collect();
    let letters_only = !chars.is_empty() && chars.iter().all(char::is_ascii_alphabetic);
    let mut indexes = Vec::new();
    for (position, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_uppercase() {
            continue;
        }
        let in_word = !letters_only
            && (position > 0 && chars[position - 1].is_ascii_alphabetic()
                || chars
                    .get(position + 1)
                    .is_some_and(char::is_ascii_alphabetic));
        if in_word {
            continue;
        }
        let index = ch as usize - 'A' as usize;
        if index < question.options.len() && !indexes.contains(&index) {
            indexes.push(index);
        }
    }
    if indexes.is_empty() || (!question.is_multiple() && indexes.len() > 1) {
        return None;
    }
    indexes.sort_unstable();
    let mut contents = Vec::with_capacity(indexes.len());
    for index in indexes {
        let content = question.options[index].content.trim();
        if content.is_empty() {
            return None;
        }
        contents.push(content.to_string());
    }
    Some(contents)
}

/// Drop code fences and backticks, turn full-width letters into ASCII, and
/// upper-case a bare letter list (`b`, `a,c`) that a model sometimes sends.
fn normalize_reply(reply: &str) -> String {
    let mut text: String = reply
        .chars()
        .map(|ch| match ch {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
            '`' => ' ',
            _ => ch,
        })
        .collect();
    text = text.replace("```", " ");
    let trimmed = text.trim();
    let bare_letter_list = trimmed.len() <= 12
        && trimmed.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    ',' | ';' | '/' | '|' | '+' | '-' | '&' | ' ' | '(' | ')'
                )
        });
    if bare_letter_list {
        text = text.to_uppercase();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(kind: &str, options: &[&str]) -> ZhsExamQuestion {
        ZhsExamQuestion {
            stem: "测试题干".into(),
            kind_name: kind.into(),
            kind_id: if kind.contains("多选") { 2 } else { 1 },
            options: options
                .iter()
                .enumerate()
                .map(|(index, content)| super::super::exam::ZhsExamOption {
                    id: index.to_string(),
                    content: (*content).to_string(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_letter_names_its_option() {
        let single = question("单选题", &["甲", "乙", "丙", "丁"]);
        assert_eq!(match_reply("B", &single), Some(vec!["乙".to_string()]));
        assert_eq!(
            match_reply("答案是：D。", &single),
            Some(vec!["丁".to_string()])
        );
        assert_eq!(
            match_reply("```\nA\n```", &single),
            Some(vec!["甲".to_string()])
        );
        assert_eq!(match_reply("ｂ", &single), Some(vec!["乙".to_string()]));
    }

    #[test]
    fn a_multiple_choice_answer_keeps_option_order() {
        let multi = question("多选题", &["甲", "乙", "丙", "丁"]);
        assert_eq!(
            match_reply("答案是 C、A", &multi),
            Some(vec!["甲".to_string(), "丙".to_string()])
        );
        assert_eq!(
            match_reply("c,a", &multi),
            Some(vec!["甲".to_string(), "丙".to_string()])
        );
        assert_eq!(
            match_reply("CA", &multi),
            Some(vec!["甲".to_string(), "丙".to_string()])
        );
        // A short English answer is still an answer.
        assert_eq!(
            match_reply("Answer: B", &question("单选题", &["甲", "乙"])),
            Some(vec!["乙".to_string()])
        );
    }

    #[test]
    fn a_true_false_answer_must_be_a_complete_verdict_or_option_letter() {
        let judge = question("判断题", &["对", "错"]);
        assert_eq!(match_reply("错", &judge), Some(vec!["错".to_string()]));
        assert_eq!(
            match_reply("正确答案：错误", &judge),
            Some(vec!["错".to_string()])
        );
        assert_eq!(
            match_reply("（对。）", &judge),
            Some(vec!["对".to_string()])
        );
        assert_eq!(match_reply("true!", &judge), Some(vec!["对".to_string()]));
        assert_eq!(match_reply("wrong", &judge), Some(vec!["错".to_string()]));
        assert_eq!(
            match_reply("该说法不正确。", &judge),
            Some(vec!["错".to_string()])
        );
        assert_eq!(
            match_reply("正确答案：该说法不正确", &judge),
            Some(vec!["错".to_string()])
        );
        assert_eq!(match_reply("对", &judge), Some(vec!["对".to_string()]));
        // Answered with a letter instead.
        assert_eq!(match_reply("A", &judge), Some(vec!["对".to_string()]));
        let reversed = question("判断题", &["错", "对"]);
        assert_eq!(match_reply("B", &reversed), Some(vec!["对".to_string()]));

        for reply in [
            "不对",
            "不正确",
            "我认为该说法不正确",
            "无法判断对错",
            "正确但是不确定",
            "对还是错",
            "对 B",
            "对？",
            "对，错",
            "正确答案：不对",
            "错?",
        ] {
            assert_eq!(match_reply(reply, &judge), None, "reply: {reply}");
        }
    }

    #[test]
    fn a_doubtful_reply_is_no_answer() {
        let single = question("单选题", &["甲", "乙", "丙", "丁"]);
        assert_eq!(match_reply("抱歉，我无法回答这个问题。", &single), None);
        // Two letters for one choice, or a letter past the last option.
        assert_eq!(match_reply("A 或 B", &single), None);
        assert_eq!(match_reply("E", &single), None);
        // A discussion is not an answer, whatever letters it contains.
        assert_eq!(match_reply("The correct answer is B.", &single), None);
        assert_eq!(match_reply("I think A is wrong, so not A.", &single), None);
        assert_eq!(match_reply("", &single), None);
        let multi = question("多选题", &["甲", "乙"]);
        assert_eq!(match_reply("无法确定", &multi), None);
    }

    #[test]
    fn the_prompt_carries_the_question_and_the_answer_format() {
        let judge = question("判断题", &["对", "错"]);
        let prompt = super::prompt(&judge);
        assert!(prompt.contains("【判断题】测试题干"), "{prompt}");
        assert!(
            prompt.contains("A. 对") && prompt.contains("B. 错"),
            "{prompt}"
        );
        assert!(prompt.contains("只回答「对」或「错」"), "{prompt}");
        let multi = question("多选题", &["甲", "乙", "丙"]);
        assert!(
            super::prompt(&multi).contains("例如 A,C"),
            "{}",
            super::prompt(&multi)
        );
    }

    #[test]
    fn the_config_refuses_to_send_a_key_over_plain_http() {
        assert!(AiAnswerConfig::new("http://api.example.com/v1", "m", "k").is_err());
        assert!(AiAnswerConfig::new("ftp://api.example.com/v1", "m", "k").is_err());
        assert!(AiAnswerConfig::new("not a url", "m", "k").is_err());
        assert!(AiAnswerConfig::new("https://api.example.com/v1/", "", "k").is_err());
        assert!(AiAnswerConfig::new("https://api.example.com/v1/", "m", "  ").is_err());
        let config = AiAnswerConfig::new(" https://api.example.com/v1/ ", " glm-4-flash ", " k ")
            .expect("valid config");
        assert_eq!(config.base_url, "https://api.example.com/v1");
        assert_eq!(config.model, "glm-4-flash");
        assert!(AiAnswerConfig::new("http://127.0.0.1:11434/v1", "m", "k").is_ok());
    }

    #[test]
    fn the_config_never_shows_its_key() {
        let config = AiAnswerConfig::new("https://api.example.com/v1", "m", "sk-secret-123")
            .expect("valid config");
        assert!(
            !format!("{config:?}").contains("sk-secret-123"),
            "{config:?}"
        );
        assert!(!format!("{config:?}").is_empty());
    }

    #[test]
    fn secrets_are_redacted_from_error_text() {
        assert_eq!(
            redact("bad key sk-1 rejected", "sk-1"),
            "bad key *** rejected"
        );
        assert_eq!(redact("nothing to hide", ""), "nothing to hide");
    }
}
