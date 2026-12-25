// SPDX-License-Identifier: MPL-2.0
//! Lua host-to-client rules transfer hooks (`on_serialize_rules`, `on_apply_rules`, `regia.rules()`),
//! plain-data security enforcement, and refusal handling (ADR-17231).

use std::collections::BTreeMap;

use regia_script_lua::{
    DEFAULT_LUA_RULES_MAX_BYTES, LuaErrorCode, LuaLimits, LuaMods, LuaRulesApplyResult, LuaRulesPayload,
    ModFiles, NoWorld, ScriptAuthority, ScriptValue, lua_rules_hash,
};

fn mod_files(id: &str, source: &str) -> ModFiles {
    ModFiles::from_map([
        (
            "luamod.ron",
            format!(
                r#"(format_version: 1, id: "{id}", name: "{id}", version: "1.0.0", entry: "main.lua", api_version: 1)"#
            ),
        ),
        ("main.lua", source.to_owned()),
    ])
}

#[test]
fn lua_host_serializes_and_client_applies_matching_rules_and_reads_regia_rules() {
    let mut host = LuaMods::new(1, LuaLimits::default()).with_authority(ScriptAuthority::Host);
    host.load(
        mod_files(
            "combat",
            r#"
function on_serialize_rules()
    return {
        gravity = 9.81,
        speed = 14.5,
        friendly_fire = false,
        mode = "skirmish",
        spawn = regia.vec3(10, 0, -5),
    }
end
"#,
        ),
        &mut NoWorld,
    )
    .expect("host mod loads");

    let mut client = LuaMods::new(2, LuaLimits::default()).with_authority(ScriptAuthority::Presentation);
    client
        .load(
            mod_files(
                "combat",
                r#"
applied_tick = -1
applied_speed = 0
function on_apply_rules(rules, apply_tick)
    applied_tick = apply_tick
    applied_speed = rules.speed
    return true
end
function on_tick(dt)
    local r = regia.rules()
    if r ~= nil then
        regia.emit("rules_check", { speed = r.speed, mode = r.mode, tick = applied_tick })
    end
end
"#,
            ),
            &mut NoWorld,
        )
        .expect("client mod loads");

    let payload = host
        .serialize_rules(&mut NoWorld, DEFAULT_LUA_RULES_MAX_BYTES)
        .expect("serialize")
        .expect("payload");
    assert_eq!(payload.hash, lua_rules_hash(&payload.bytes));
    assert_eq!(host.rules_hash(), Some(payload.hash));

    let res = client.apply_rules(
        &mut NoWorld,
        &payload.bytes,
        payload.hash,
        0,
        DEFAULT_LUA_RULES_MAX_BYTES,
    );
    assert_eq!(
        res,
        LuaRulesApplyResult::Applied {
            local_hash: payload.hash
        }
    );
    assert_eq!(client.rules_hash(), Some(payload.hash));

    client.call_tick(&mut NoWorld, 1.0 / 60.0);
    let emitted = client.drain_emitted();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].name, "rules_check");
    if let ScriptValue::Map(ref map) = emitted[0].value {
        assert_eq!(map.get("speed"), Some(&ScriptValue::Number(14.5)));
        assert_eq!(map.get("mode"), Some(&ScriptValue::String("skirmish".to_owned())));
        assert_eq!(map.get("tick"), Some(&ScriptValue::Number(0.0)));
    } else {
        panic!("expected map payload, got {:?}", emitted[0].value);
    }

    // Mid-match update at apply_tick = 240 updates both hash and regia.rules().
    let mut updated = BTreeMap::new();
    let mut inner = BTreeMap::new();
    inner.insert("speed".to_owned(), ScriptValue::Number(22.0));
    inner.insert("mode".to_owned(), ScriptValue::String("overtime".to_owned()));
    updated.insert("combat".to_owned(), ScriptValue::Map(inner));
    let v2 = LuaRulesPayload::from_value(&ScriptValue::Map(updated), DEFAULT_LUA_RULES_MAX_BYTES)
        .expect("encode v2");
    assert_ne!(v2.hash, payload.hash);

    let res2 = client.apply_rules(&mut NoWorld, &v2.bytes, v2.hash, 240, DEFAULT_LUA_RULES_MAX_BYTES);
    assert_eq!(res2, LuaRulesApplyResult::Applied { local_hash: v2.hash });
    client.call_tick(&mut NoWorld, 1.0 / 60.0);
    let emitted2 = client.drain_emitted();
    assert_eq!(emitted2.len(), 1);
    if let ScriptValue::Map(ref map) = emitted2[0].value {
        assert_eq!(map.get("speed"), Some(&ScriptValue::Number(22.0)));
        assert_eq!(map.get("mode"), Some(&ScriptValue::String("overtime".to_owned())));
        assert_eq!(map.get("tick"), Some(&ScriptValue::Number(240.0)));
    } else {
        panic!("expected map payload");
    }
}

#[test]
fn lua_client_refusal_keeps_previous_rules_and_hash() {
    let mut client = LuaMods::new(3, LuaLimits::default()).with_authority(ScriptAuthority::Presentation);
    client
        .load(
            mod_files(
                "rules_mod",
                r#"
function on_apply_rules(rules, apply_tick)
    if rules.requires_expansion then
        return false, "missing_content"
    end
    return true
end
"#,
            ),
            &mut NoWorld,
        )
        .expect("loads");

    let mut base = BTreeMap::new();
    base.insert("requires_expansion".to_owned(), ScriptValue::Bool(false));
    let base_payload = client
        .set_rules(ScriptValue::Map(base), DEFAULT_LUA_RULES_MAX_BYTES)
        .expect("set base");

    let mut dlc = BTreeMap::new();
    dlc.insert("requires_expansion".to_owned(), ScriptValue::Bool(true));
    let dlc_payload =
        LuaRulesPayload::from_value(&ScriptValue::Map(dlc), DEFAULT_LUA_RULES_MAX_BYTES).expect("encode dlc");

    let res = client.apply_rules(
        &mut NoWorld,
        &dlc_payload.bytes,
        dlc_payload.hash,
        0,
        DEFAULT_LUA_RULES_MAX_BYTES,
    );
    assert_eq!(
        res,
        LuaRulesApplyResult::Refused {
            local_hash: base_payload.hash,
            reason: "missing_content".to_owned(),
        }
    );
    assert_eq!(client.rules_hash(), Some(base_payload.hash));
}

#[test]
fn lua_rules_rejects_corrupt_oversize_and_non_plain_data_before_calling_lua() {
    let mut client = LuaMods::new(4, LuaLimits::default()).with_authority(ScriptAuthority::Presentation);
    client
        .load(
            mod_files(
                "guard",
                r#"
function on_apply_rules(rules, apply_tick)
    regia.emit("hook_ran", true)
    return true
end
"#,
            ),
            &mut NoWorld,
        )
        .expect("loads");

    let valid =
        LuaRulesPayload::from_value(&ScriptValue::String("x".repeat(128)), DEFAULT_LUA_RULES_MAX_BYTES)
            .expect("encode");

    // 1. Corrupted bytes rejected before Lua hook runs.
    let mut corrupt = valid.bytes.clone();
    corrupt[valid.bytes.len() - 1] ^= 0xFF;
    let res = client.apply_rules(&mut NoWorld, &corrupt, valid.hash, 0, DEFAULT_LUA_RULES_MAX_BYTES);
    assert_eq!(
        res,
        LuaRulesApplyResult::Refused {
            local_hash: 0,
            reason: "corrupt_transfer".to_owned(),
        }
    );
    assert!(
        client.drain_emitted().is_empty(),
        "Lua hook must not run on corrupt bytes"
    );

    // 2. Oversize payload rejected before Lua hook runs.
    let res_over = client.apply_rules(&mut NoWorld, &valid.bytes, valid.hash, 0, 32);
    assert_eq!(
        res_over,
        LuaRulesApplyResult::Refused {
            local_hash: 0,
            reason: "oversize_transfer".to_owned(),
        }
    );
    assert!(
        client.drain_emitted().is_empty(),
        "Lua hook must not run on oversize bytes"
    );

    // 3. Host mod attempting to serialize a function (non-plain code) is refused.
    let mut bad_host = LuaMods::new(5, LuaLimits::default()).with_authority(ScriptAuthority::Host);
    bad_host
        .load(
            mod_files(
                "bad",
                r#"
function on_serialize_rules()
    return { fn_field = function() return 1 end }
end
"#,
            ),
            &mut NoWorld,
        )
        .expect("loads");
    let err = bad_host
        .serialize_rules(&mut NoWorld, DEFAULT_LUA_RULES_MAX_BYTES)
        .expect_err("functions must not serialize into rules payload");
    assert_eq!(err.code, LuaErrorCode::Runtime);
}
