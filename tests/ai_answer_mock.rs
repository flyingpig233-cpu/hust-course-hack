//! HTTP-level tests for answering a question with an OpenAI-compatible model.
//!
//! A one-shot local endpoint answers each request with a canned reply, so
//! the request shape (path, authorization, model, prompt) and the handling of
//! a provider's error are checked without any real model or key.

use hust_course_hack::zhihuishu::{
    AiAnswerConfig, ZhsExamOption, ZhsExamQuestion, answer_question,
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

const KEY: &str = "test-key-must-stay-secret";

#[derive(Clone)]
struct Captured {
    head: String,
    body: String,
}

fn read_request(stream: &mut TcpStream) -> Captured {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let read = stream.read(&mut chunk).expect("read the request");
        assert!(read > 0, "the request ended before its headers");
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&bytes[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().expect("content length"))
        })
        .unwrap_or(0);
    while bytes.len() < header_end + content_length {
        let read = stream.read(&mut chunk).expect("read the body");
        assert!(read > 0, "the request ended before its body");
        bytes.extend_from_slice(&chunk[..read]);
    }
    Captured {
        head,
        body: String::from_utf8_lossy(&bytes[header_end..header_end + content_length]).to_string(),
    }
}

/// An endpoint that answers the next requests with `replies`, in order.
fn spawn_endpoint(
    replies: Vec<(u16, &'static str)>,
) -> (String, Arc<Mutex<Vec<Captured>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the mock endpoint");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    let handle = thread::spawn(move || {
        for (status, body) in replies {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let request = read_request(&mut stream);
            sink.lock().expect("captured").push(request);
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (base, captured, handle)
}

fn single_choice_question() -> ZhsExamQuestion {
    ZhsExamQuestion {
        id: "q-1".into(),
        stem: "测试题干".into(),
        kind_id: 1,
        kind_name: "单选题".into(),
        options: ["甲", "乙", "丙"]
            .iter()
            .enumerate()
            .map(|(index, content)| ZhsExamOption {
                id: index.to_string(),
                content: (*content).to_string(),
            })
            .collect(),
        score: 2,
        eid: None,
    }
}

fn config(base: &str) -> AiAnswerConfig {
    AiAnswerConfig::new(&format!("{base}/v1"), "test-model", KEY).expect("valid config")
}

#[tokio::test]
async fn asks_the_model_and_maps_its_letter_to_the_option() {
    let (base, captured, server) = spawn_endpoint(vec![(
        200,
        r#"{"choices":[{"message":{"role":"assistant","content":"B"}}]}"#,
    )]);
    let answer = answer_question(&config(&base), &single_choice_question())
        .await
        .expect("the model answered")
        .expect("the letter names an option");
    server.join().expect("server thread");
    assert_eq!(answer.contents, vec!["乙".to_string()]);
    assert_eq!(answer.reply, "B");

    let requests = captured.lock().expect("captured").to_vec();
    assert_eq!(requests.len(), 1);
    let first_line = requests[0].head.lines().next().expect("request line");
    assert!(
        first_line.starts_with("POST /v1/chat/completions HTTP/1.1"),
        "{first_line}"
    );
    assert!(
        requests[0]
            .head
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("authorization: Bearer {KEY}"))),
        "the key travels in the authorization header"
    );
    let body: serde_json::Value = serde_json::from_str(&requests[0].body).expect("JSON body");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], false);
    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    let prompt = messages[1]["content"].as_str().expect("prompt");
    assert!(prompt.contains("【单选题】测试题干"), "{prompt}");
    assert!(
        prompt.contains("A. 甲") && prompt.contains("C. 丙"),
        "{prompt}"
    );
    // Only the question is sent: no key, no answers of other questions.
    assert!(!prompt.contains(KEY), "the key is not part of the prompt");
}

#[tokio::test]
async fn a_reply_that_names_no_option_is_no_answer() {
    let (base, _captured, server) = spawn_endpoint(vec![(
        200,
        r#"{"choices":[{"message":{"content":"抱歉，我无法回答这个问题。"}}]}"#,
    )]);
    let answer = answer_question(&config(&base), &single_choice_question())
        .await
        .expect("the request succeeded");
    server.join().expect("server thread");
    assert!(answer.is_none(), "nothing is guessed: {answer:?}");
}

#[tokio::test]
async fn a_provider_error_never_shows_the_key() {
    // Providers like to echo the rejected credential in the error body.
    let (base, _captured, server) = spawn_endpoint(vec![(
        401,
        r#"{"error":{"message":"Invalid API key: test-key-must-stay-secret"}}"#,
    )]);
    let error = answer_question(&config(&base), &single_choice_question())
        .await
        .expect_err("the endpoint refused the key");
    server.join().expect("server thread");
    let message = format!("{error:#}");
    assert!(message.contains("401"), "{message}");
    assert!(!message.contains(KEY), "the key leaked into: {message}");
    assert!(
        !format!("{error:?}").contains(KEY),
        "the key leaked into: {error:?}"
    );
}

#[tokio::test]
async fn a_reply_that_is_not_json_is_an_error() {
    let (base, _captured, server) = spawn_endpoint(vec![(
        200,
        "<html>gateway error: test-key-must-stay-secret</html>",
    )]);
    let error = answer_question(&config(&base), &single_choice_question())
        .await
        .expect_err("not JSON");
    server.join().expect("server thread");
    let message = format!("{error:#}");
    assert!(message.contains("不是 JSON"), "{message}");
    assert!(!message.contains(KEY), "the key leaked into: {message}");
    assert!(
        message.contains("***"),
        "the snippet should be redacted: {message}"
    );
    assert!(
        !format!("{error:?}").contains(KEY),
        "the key leaked into: {error:?}"
    );
}

#[tokio::test]
async fn an_endpoint_that_is_not_there_is_reported() {
    // Bind and drop a listener: nothing answers on that port any more.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    drop(listener);
    let error = answer_question(&config(&base), &single_choice_question())
        .await
        .expect_err("connection refused");
    assert!(format!("{error:#}").contains("无法连接"), "{error:#}");
}
