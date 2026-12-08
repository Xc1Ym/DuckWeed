//! Tool-call pairing rules for the protocol history.
//!
//! A valid conversation has one invariant around tool calls: every assistant
//! message with `tool_calls` is immediately followed by one `tool` message per
//! call. Providers serialize the history in order, so a result that drifted away
//! from its call (an interrupted turn, an old archive whose synthetic result was
//! appended at the end) makes the next request invalid.
//!
//! [`pair_history`] repairs a copy of the history: orphan results that can be
//! attributed to a call are moved back next to it, only truly missing results
//! are synthesised, and duplicate results of the same call are dropped (a
//! provider would reject the replay otherwise). The rule is shared by the
//! runtime repair (on cancellation, failure and `clear`) and by both archive
//! directions.

use harness_llm::{Message, Role};

/// Return a copy of `history` where every `tool_calls` block owns exactly one
/// result per call and the results sit directly after their call.
///
/// A `tool` message belongs to the nearest preceding assistant that declared
/// its `tool_call_id`; when no assistant declared it, the message is unowned.
/// The repair performs three actions:
/// - a result owned by the assistant but located outside its block is moved
///   back into the block (content preserved);
/// - a call with no owned result anywhere gets a synthetic result
///   `（工具未完成：{reason}）`;
/// - when one assistant has several results for the same id, only the earliest
///   one is kept and the duplicates are dropped.
///
/// A `tool` message that cannot be attributed to any call stays where it is.
/// Already-paired histories are returned unchanged, and pairing the output again
/// is a no-op.
pub(crate) fn pair_history(history: &[Message], reason: &str) -> Vec<Message> {
    // Ownership: a `tool` message belongs to the nearest preceding assistant
    // that declared its id. Reused ids therefore split naturally per round.
    let mut latest: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut owner: Vec<Option<usize>> = vec![None; history.len()];
    for (index, message) in history.iter().enumerate() {
        match message.role {
            Role::Assistant => {
                for call in &message.tool_calls {
                    latest.insert(call.id.as_str(), index);
                }
            }
            Role::Tool => {
                owner[index] = message
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| latest.get(id).copied());
            }
            _ => {}
        }
    }

    // The contiguous tool run after each assistant with calls is its block.
    let mut in_block = vec![false; history.len()];
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < history.len() {
        if history[index].role == Role::Assistant && !history[index].tool_calls.is_empty() {
            let mut end = index + 1;
            while end < history.len() && history[end].role == Role::Tool {
                in_block[end] = true;
                end += 1;
            }
            blocks.push((index, end));
            index = end;
        } else {
            index += 1;
        }
    }

    let mut dropped = vec![false; history.len()];
    let mut moved = vec![false; history.len()];
    let mut extras: Vec<(usize, Vec<Message>)> = Vec::new();
    for &(assistant, end) in &blocks {
        let mut declared: Vec<&str> = Vec::new();
        for call in &history[assistant].tool_calls {
            if !declared.contains(&call.id.as_str()) {
                declared.push(call.id.as_str());
            }
        }
        let mut appended: Vec<Message> = Vec::new();
        for id in declared {
            let owned: Vec<usize> = (0..history.len())
                .filter(|slot| {
                    owner[*slot] == Some(assistant)
                        && history[*slot].role == Role::Tool
                        && history[*slot].tool_call_id.as_deref() == Some(id)
                })
                .collect();
            let inside: Vec<usize> = owned
                .iter()
                .copied()
                .filter(|slot| *slot > assistant && *slot < end)
                .collect();
            if let Some(&first) = inside.first() {
                // Keep the earliest in-block result, drop every duplicate.
                for &slot in &inside {
                    if slot != first {
                        dropped[slot] = true;
                    }
                }
                for &slot in owned.iter().filter(|slot| !inside.contains(slot)) {
                    dropped[slot] = true;
                }
            } else if let Some(&first) = owned.first() {
                // The result drifted out of the block (possibly into the next
                // round's block): move the earliest one back, drop the rest.
                moved[first] = true;
                appended.push(history[first].clone());
                for &slot in owned.iter().skip(1) {
                    dropped[slot] = true;
                }
            } else {
                appended.push(Message::tool_result(
                    id,
                    format!("（工具未完成：{reason}）"),
                ));
            }
        }
        if appended.is_empty() {
            continue;
        }
        // Append after the last message of the block that is still there; the
        // assistant itself is always a valid anchor.
        let mut anchor = assistant;
        for slot in assistant + 1..end {
            if !dropped[slot] && !moved[slot] {
                anchor = slot;
            }
        }
        extras.push((anchor, appended));
    }

    let extra_count: usize = extras.iter().map(|(_, messages)| messages.len()).sum();
    let mut paired = Vec::with_capacity(history.len() + extra_count);
    let mut pending = extras.into_iter().peekable();
    for (index, message) in history.iter().enumerate() {
        if dropped[index] || moved[index] {
            continue;
        }
        paired.push(message.clone());
        while let Some((anchor, _)) = pending.peek() {
            if *anchor != index {
                break;
            }
            if let Some((_, messages)) = pending.next() {
                paired.extend(messages);
            }
        }
    }
    paired
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_llm::ToolCall;

    fn call(id: &str) -> ToolCall {
        ToolCall::new(id, "read", "{}")
    }

    fn assistant_with_calls(ids: &[&str]) -> Message {
        Message::assistant_with_tool_calls("", ids.iter().map(|id| call(id)).collect())
    }

    #[test]
    fn an_intermediate_missing_result_is_inserted_after_its_call() {
        let history = vec![
            Message::user("准备"),
            assistant_with_calls(&["call_a"]),
            Message::user("中间的用户消息"),
            Message::assistant("后面的回答"),
        ];
        let paired = pair_history(&history, "会话已检测");
        let expected = vec![
            Message::user("准备"),
            assistant_with_calls(&["call_a"]),
            Message::tool_result("call_a", "（工具未完成：会话已检测）"),
            Message::user("中间的用户消息"),
            Message::assistant("后面的回答"),
        ];
        assert_eq!(paired, expected);
    }

    #[test]
    fn a_reused_call_id_is_paired_per_round() {
        let history = vec![
            assistant_with_calls(&["call_0"]),
            Message::tool_result("call_0", "第一轮结果"),
            Message::assistant("继续"),
            assistant_with_calls(&["call_0"]),
        ];
        let paired = pair_history(&history, "会话已检测");
        let results: Vec<&Message> = paired
            .iter()
            .filter(|message| message.role == Role::Tool)
            .collect();
        assert_eq!(results.len(), 2, "each round needs its own result");
        assert_eq!(results[0].tool_call_id.as_deref(), Some("call_0"));
        assert_eq!(results[1].tool_call_id.as_deref(), Some("call_0"));
        assert_eq!(paired.len(), 5);
    }

    #[test]
    fn a_missing_result_follows_the_existing_block_results() {
        let history = vec![
            assistant_with_calls(&["call_1", "call_2"]),
            Message::tool_result("call_1", "第一个结果"),
        ];
        let paired = pair_history(&history, "会话已检测");
        assert_eq!(paired.len(), 3);
        assert_eq!(paired[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(paired[2].tool_call_id.as_deref(), Some("call_2"));
        assert!(paired[2].content.contains("会话已检测"));
    }

    #[test]
    fn a_trailing_old_archive_result_moves_back_to_its_call() {
        let history = vec![
            Message::user("准备"),
            assistant_with_calls(&["call_a"]),
            Message::user("中间的用户消息"),
            Message::assistant("后面的回答"),
            Message::tool_result("call_a", "（工具未完成：会话已保存）"),
        ];
        let paired = pair_history(&history, "会话已恢复");
        assert_eq!(paired.len(), history.len(), "no message is dropped");
        assert_eq!(paired[1], assistant_with_calls(&["call_a"]));
        assert_eq!(paired[2].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(paired[2].content, "（工具未完成：会话已保存）");
        assert_eq!(paired[3].content, "中间的用户消息");
    }

    #[test]
    fn an_unowned_tool_message_stays_in_place() {
        let history = vec![
            Message::tool_result("x", "无主的旧结果"),
            Message::user("继续"),
        ];
        let paired = pair_history(&history, "会话已检测");
        assert_eq!(paired, history);
    }

    // ---- the nine documented cases ---------------------------------------

    fn tool(id: &str) -> Message {
        Message::tool_result(id, format!("{id} 结果"))
    }

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    fn synthetic(id: &str) -> Message {
        Message::tool_result(id, "（工具未完成：测试原因）")
    }

    #[test]
    fn a_result_from_the_next_block_moves_back() {
        let history = vec![
            user("准备"),
            assistant_with_calls(&["a"]),
            assistant_with_calls(&["b"]),
            tool("b"),
            tool("a"),
        ];
        let expected = vec![
            user("准备"),
            assistant_with_calls(&["a"]),
            tool("a"),
            assistant_with_calls(&["b"]),
            tool("b"),
        ];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn a_late_result_of_the_first_round_moves_back_and_the_second_gets_synthetic() {
        let history = vec![
            assistant_with_calls(&["a"]),
            assistant_with_calls(&["b"]),
            tool("a"),
        ];
        let expected = vec![
            assistant_with_calls(&["a"]),
            tool("a"),
            assistant_with_calls(&["b"]),
            synthetic("b"),
        ];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn a_duplicate_inside_the_block_is_dropped() {
        let history = vec![assistant_with_calls(&["a"]), tool("a"), tool("a")];
        let expected = vec![assistant_with_calls(&["a"]), tool("a")];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn a_duplicate_outside_the_block_is_dropped() {
        let history = vec![
            assistant_with_calls(&["a"]),
            tool("a"),
            user("中间"),
            tool("a"),
        ];
        let expected = vec![assistant_with_calls(&["a"]), tool("a"), user("中间")];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn a_duplicated_declaration_counts_as_one_id() {
        let history = vec![assistant_with_calls(&["a", "a"]), tool("a")];
        let expected = vec![assistant_with_calls(&["a", "a"]), tool("a")];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn a_missing_duplicated_declaration_gets_one_result() {
        let history = vec![assistant_with_calls(&["a", "a"])];
        let expected = vec![assistant_with_calls(&["a", "a"]), synthetic("a")];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn a_moved_result_and_a_dropped_duplicate_combine() {
        let history = vec![
            assistant_with_calls(&["a"]),
            assistant_with_calls(&["b"]),
            tool("a"),
            tool("a"),
            tool("b"),
        ];
        let expected = vec![
            assistant_with_calls(&["a"]),
            tool("a"),
            assistant_with_calls(&["b"]),
            tool("b"),
        ];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn an_unowned_result_stays_before_the_call() {
        let history = vec![tool("b"), assistant_with_calls(&["a"]), tool("a")];
        assert_eq!(pair_history(&history, "测试原因"), history);
    }

    #[test]
    fn a_reused_id_across_rounds_is_paired_independently() {
        let history = vec![
            assistant_with_calls(&["a", "b"]),
            tool("a"),
            assistant_with_calls(&["b"]),
            tool("b"),
            tool("b"),
        ];
        let expected = vec![
            assistant_with_calls(&["a", "b"]),
            tool("a"),
            synthetic("b"),
            assistant_with_calls(&["b"]),
            tool("b"),
        ];
        assert_eq!(pair_history(&history, "测试原因"), expected);
    }

    #[test]
    fn the_pairing_invariants_hold_for_small_histories() {
        let alphabet: Vec<Message> = vec![
            user("用户"),
            assistant_with_calls(&["a"]),
            assistant_with_calls(&["b"]),
            assistant_with_calls(&["a", "b"]),
            tool("a"),
            tool("b"),
        ];
        for length in 1..=5usize {
            let mut counters = vec![0usize; length];
            loop {
                let history: Vec<Message> = counters
                    .iter()
                    .map(|index| alphabet[*index].clone())
                    .collect();
                let paired = pair_history(&history, "测试原因");
                assert_invariants(&history, &paired);
                assert_eq!(
                    pair_history(&paired, "测试原因"),
                    paired,
                    "pairing must be idempotent for {history:?}"
                );
                // advance the mixed-radix counter
                let mut position = 0;
                loop {
                    if position == length {
                        break;
                    }
                    counters[position] += 1;
                    if counters[position] < alphabet.len() {
                        break;
                    }
                    counters[position] = 0;
                    position += 1;
                }
                if position == length {
                    break;
                }
            }
        }
    }

    /// The five pairing invariants: ownership, exactly one result per call,
    /// duplicates dropped, content preserved, and idempotence.
    fn assert_invariants(input: &[Message], output: &[Message]) {
        // Invariant 1: ownership = nearest preceding assistant declaring the id.
        fn owners(messages: &[Message]) -> Vec<Option<usize>> {
            let mut latest: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            let mut owner = Vec::with_capacity(messages.len());
            for (index, message) in messages.iter().enumerate() {
                match message.role {
                    Role::Assistant => {
                        for call in &message.tool_calls {
                            latest.insert(call.id.as_str(), index);
                        }
                        owner.push(None);
                    }
                    Role::Tool => owner.push(
                        message
                            .tool_call_id
                            .as_deref()
                            .and_then(|id| latest.get(id).copied()),
                    ),
                    _ => owner.push(None),
                }
            }
            owner
        }

        let owner = owners(output);
        // Invariant 2: every distinct declared id owns exactly one result in
        // the assistant's contiguous tool block.
        for (index, message) in output.iter().enumerate() {
            if message.role != Role::Assistant || message.tool_calls.is_empty() {
                continue;
            }
            let mut end = index + 1;
            while end < output.len() && output[end].role == Role::Tool {
                end += 1;
            }
            let mut declared: Vec<&str> = Vec::new();
            for call in &message.tool_calls {
                if !declared.contains(&call.id.as_str()) {
                    declared.push(call.id.as_str());
                }
            }
            for id in declared {
                let mut owned = 0;
                for slot in index + 1..end {
                    if owner[slot] == Some(index)
                        && output[slot].tool_call_id.as_deref() == Some(id)
                    {
                        owned += 1;
                    }
                }
                assert_eq!(
                    owned, 1,
                    "call {id} of assistant {index} needs exactly one result in its block: {output:?}"
                );
            }
        }
        // Invariant 3: duplicates for one owner+id are gone; unowned tool
        // messages survive untouched and in order, and non-tool messages keep
        // their content and relative order.
        let mut seen: std::collections::HashSet<(usize, String)> = std::collections::HashSet::new();
        for (index, message) in output.iter().enumerate() {
            if message.role == Role::Tool {
                if let Some(owner_index) = owner[index] {
                    let id = message.tool_call_id.clone().unwrap_or_default();
                    assert!(
                        seen.insert((owner_index, id)),
                        "duplicate result for owner {owner_index}: {output:?}"
                    );
                    if !message.content.starts_with("（工具未完成：") {
                        assert!(
                            input.iter().any(|original| original == message),
                            "moved results keep their content: {message:?}"
                        );
                    }
                } else {
                    assert!(
                        input.iter().any(|original| original == message),
                        "unowned tool messages are preserved"
                    );
                }
            }
        }
        let plain = |message: &Message| message.role != Role::Tool;
        let input_plain: Vec<&Message> = input.iter().filter(|m| plain(m)).collect();
        let output_plain: Vec<&Message> = output.iter().filter(|m| plain(m)).collect();
        assert_eq!(
            input_plain, output_plain,
            "non-tool messages stay unchanged"
        );
        // Invariant 4: no content rewriting except synthetic results, and the
        // only messages dropped are duplicate results of one owner + id.
        let owner_in = owners(input);
        let mut seen_in: std::collections::HashSet<(usize, String)> =
            std::collections::HashSet::new();
        let mut duplicates_in = 0usize;
        for (index, message) in input.iter().enumerate() {
            if message.role == Role::Tool {
                if let Some(owner_index) = owner_in[index] {
                    let id = message.tool_call_id.clone().unwrap_or_default();
                    if !seen_in.insert((owner_index, id)) {
                        duplicates_in += 1;
                    }
                }
            }
        }
        assert!(
            output.len() + duplicates_in >= input.len(),
            "only duplicate results may be dropped: input={input:?} output={output:?}"
        );
        // Invariant 5: pairing is a fixed point (idempotence checked by caller).
        assert_eq!(owners(output), owner);
    }

    #[test]
    fn an_already_paired_history_is_unchanged_and_pairing_is_idempotent() {
        let history = vec![
            Message::user("问题"),
            assistant_with_calls(&["call_1"]),
            Message::tool_result("call_1", "结果"),
            assistant_with_calls(&["call_2", "call_3"]),
            Message::tool_result("call_2", "二"),
            Message::tool_result("call_3", "三"),
        ];
        let paired = pair_history(&history, "会话已保存");
        assert_eq!(paired, history);
        assert_eq!(pair_history(&paired, "会话已保存"), paired);
    }
}
