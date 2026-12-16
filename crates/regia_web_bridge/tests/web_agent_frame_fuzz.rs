// SPDX-License-Identifier: MPL-2.0
//! Seed-stable mutation run over the page side's frame handling: whatever text reaches
//! `window.regiaAgent.call`, the facade never panics, never answers before authorization, and
//! every answer is a well-formed bridge frame whose JSON-RPC responses carry the request's id.

mod common;

use common::{Fixture, ORIGIN, req};
use regia_web_bridge::BridgeToken;
use regia_web_bridge::devtools::in_process::SteppedHost;
use regia_web_bridge::facade::{Answer, Facade};
use regia_web_bridge::wire::{BRIDGE_PROTOCOL, FromPage, ToPage};
use serde_json::{Value, json};

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn seeds(token: &BridgeToken) -> Vec<String> {
    let call = |method: &str, params: Value| {
        serde_json::to_string(&ToPage::Call {
            protocol: BRIDGE_PROTOCOL.into(),
            token: Some(token.expose().into()),
            seq: 1,
            origin: ORIGIN.into(),
            frame: "top".into(),
            request: req(json!(7), method, params),
            lease_ms: None,
        })
        .expect("encode")
    };
    vec![
        call("agent.hello", json!({})),
        call("play.step", json!({ "frames": 3 })),
        call(
            "play.wait_until",
            json!({ "condition": { "resource": { "name": "Score", "op": ">=", "value": 2 } }, "timeout_frames": 4 }),
        ),
        call(
            "play.expect",
            json!({ "assertions": [{ "condition": { "resource": { "name": "Score", "op": "==", "value": 0 } } }] }),
        ),
        call(
            "seeing.screenshot",
            json!({ "target": "offscreen", "width": 2, "height": 2 }),
        ),
        call("play.inject_input", json!({ "events": [{ "type": "key" }] })),
        call("web.capabilities", json!({})),
        serde_json::to_string(&ToPage::Cancel {
            protocol: BRIDGE_PROTOCOL.into(),
            token: Some(token.expose().into()),
            seq: 1,
        })
        .expect("encode"),
    ]
}

fn mutate(rng: &mut Rng, text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for _ in 0..1 + rng.below(4) {
        if bytes.is_empty() {
            break;
        }
        let at = rng.below(bytes.len());
        match rng.below(5) {
            0 => {
                bytes.remove(at);
            }
            1 => bytes.insert(at, b"{}[]\":,0-e9tnfa\\"[rng.below(16)]),
            2 => bytes[at] = (rng.next() & 0x7f) as u8,
            3 => bytes.truncate(at),
            _ => {
                let len = rng.below(bytes.len() - at).min(16);
                let chunk: Vec<u8> = bytes[at..at + len].to_vec();
                bytes.splice(at..at, chunk);
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn check(answer: &Answer, facade: &mut Facade) {
    if let Answer::Now(frame) = answer {
        let text = serde_json::to_string(frame).expect("answers encode");
        assert!(
            serde_json::from_str::<FromPage>(&text).is_ok(),
            "answer round-trips: {text}"
        );
    }
    for reply in facade.take_completed() {
        assert_eq!(reply.response["jsonrpc"], "2.0", "{reply:?}");
        assert!(
            reply.response.get("result").is_some() != reply.response.get("error").is_some(),
            "{reply:?}"
        );
    }
}

#[test]
fn mutated_frames_never_panic_or_answer_unauthorized() {
    let token = BridgeToken::parse(&"0123456789abcdef".repeat(4)).expect("token");
    let seeds = seeds(&token);
    let mut rng = Rng(0x5eed_0fb2_1d6e);

    // Unauthorized facade: nothing is ever accepted.
    let mut host = Fixture::new();
    let mut facade = Facade::new();
    for i in 0..2000 {
        let text = mutate(&mut rng, &seeds[i % seeds.len()]);
        let answer = facade.handle(&mut host, &text);
        assert!(
            !matches!(answer, Answer::Later(_)),
            "accepted before authorization: {text}"
        );
        check(&answer, &mut facade);
    }

    // Authorized facade: mutated calls are refused or answered, never panic; frames keep ticking.
    let authorize = serde_json::to_string(&ToPage::Authorize {
        protocol: BRIDGE_PROTOCOL.into(),
        token: token.expose().into(),
        origin: ORIGIN.into(),
        frame: "top".into(),
    })
    .expect("encode");
    assert!(matches!(
        facade.handle(&mut host, &authorize),
        Answer::Now(FromPage::Authorized { .. })
    ));
    for i in 0..4000 {
        let text = mutate(&mut rng, &seeds[i % seeds.len()]);
        let answer = facade.handle(&mut host, &text);
        check(&answer, &mut facade);
        host.run_frame();
        facade.tick(&mut host, i as f64 * 16.0);
        check(&Answer::Later(0), &mut facade);
        if facade.pending().len() > 32 {
            facade.cancel_all(&mut host);
            check(&Answer::Later(0), &mut facade);
        }
    }
    // The facade still works afterwards.
    facade.cancel_all(&mut host);
    facade.take_completed();
    assert!(matches!(facade.handle(&mut host, &seeds[0]), Answer::Later(1)));
    let replies = facade.take_completed();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].response["id"], json!(7));
}
