// SPDX-License-Identifier: MPL-2.0
//! Ability prediction, rollback and effect replication (spec 53 § 2.8, ADR-10429).
//!
//! In-process conditioned links, seeded, virtual time. No sleeps and no wall-clock asserts.
//! Covers `AbilityPredictor` in `regia_framework::abilities`.

use regia_app::prelude::*;
use regia_framework::abilities::*;
use regia_framework::tags::Tag;

const OWNER_KEY: u64 = 0xA817_7E57;
const EXTRA_TICKS: u32 = 15;

fn t(name: &str) -> Tag {
    Tag::new(name).expect("valid tag")
}

fn new_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins(AbilityPlugin::default());
    step(&mut app);
    app
}

fn step(app: &mut App) {
    let before = app
        .world()
        .get_resource::<AbilityCounters>()
        .map_or(0, |c| c.tick);
    for _ in 0..4 {
        app.update();
        if app
            .world()
            .get_resource::<AbilityCounters>()
            .is_some_and(|c| c.tick > before)
        {
            return;
        }
    }
    panic!("the fixed step did not run");
}

fn modifier(attr: &str, op: ModOp, amount: f32) -> Modifier {
    Modifier {
        attribute: attr.to_owned(),
        op,
        amount: Magnitude::Const(amount),
        per_stack: false,
        when: None,
    }
}

/// A bolt that costs 10 mana and carries a short cooldown. The run site is `OwnerPredicts`.
fn bolt_app(mana: f32) -> (App, Entity, GrantId) {
    let mut app = new_app();
    let owner = {
        let attrs = Attributes::from_list([Attribute::new("mana", mana, 0.0, 100.0)]).expect("attributes");
        app.world_mut().spawn(attrs).id()
    };
    let mut cost = EffectAsset::new(Lifetime::Instant);
    cost.base_edits = vec![modifier("mana", ModOp::AddPre, -10.0)];
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_effect("cost", cost);
    let mut cd = EffectAsset::new(Lifetime::Timed(Magnitude::Const(4.0 / 60.0)));
    cd.status_tags = vec![t("Cooldown.Bolt")];
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_effect("cd", cd);
    let mut bolt = AbilityAsset::new("bolt");
    bolt.cost = Some("cost".into());
    bolt.cooldown = Some("cd".into());
    bolt.run_site = RunSite::OwnerPredicts;
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_ability("bolt", bolt);
    let grant = grant_ability(app.world_mut(), owner, "bolt", GrantOptions::default()).expect("grant");
    (app, owner, grant)
}

fn mana(app: &App, owner: Entity) -> f32 {
    app.world()
        .get::<Attributes>(owner)
        .and_then(|attrs| attrs.base(AttrId::of("mana")))
        .expect("mana")
}

fn cooldown_remaining(app: &App, owner: Entity) -> Option<u32> {
    app.world().get::<AppliedEffects>(owner).and_then(|list| {
        list.list
            .iter()
            .find(|effect| effect.asset == "cd")
            .map(|effect| effect.remaining_ticks)
    })
}

fn intent_of(result: Result<IntentSeq, PredictFailure>) -> (IntentSeq, bool) {
    match result {
        Ok(intent) => (intent, true),
        Err(PredictFailure::LocallyRefused { intent, .. }) => (intent, false),
        Err(other) => panic!("prediction failed: {other:?}"),
    }
}

/// One conditioned exchange: the authority's world and the predictor's world.
struct Ends<'a> {
    authority: &'a mut AbilityAuthority,
    server: &'a mut App,
    server_owner: Entity,
    predictor: &'a mut AbilityPredictor,
    client: &'a mut App,
    client_owner: Entity,
}

fn ingest(link: &mut AbilityLink, up: Vec<Vec<u8>>, down: Vec<Vec<u8>>, ends: &mut Ends<'_>) {
    let mut replies = Vec::new();
    for packet in up {
        if let Some(reply) = ends
            .authority
            .on_packet(ends.server.world_mut(), ends.server_owner, &packet)
        {
            replies.push(reply);
        }
    }
    let mut toward_client = down;
    for reply in replies {
        toward_client.extend(link.send_down(reply));
    }
    for packet in toward_client {
        let _ = ends
            .predictor
            .on_packet(ends.client.world_mut(), ends.client_owner, &packet);
    }
}

fn advance_link(link: &mut AbilityLink, ms: u64, ends: &mut Ends<'_>) {
    let (up, down) = link.advance(ms);
    ingest(link, up, down, ends);
}

#[test]
fn section_7_roundtrip_and_a_different_section_is_refused() {
    let packet = AbilityPacket::Reject {
        entity_key: OWNER_KEY,
        grant: 1,
        intent: 4,
        cause: RefusalCause::CannotAfford,
    };
    let bytes = encode(&packet).expect("encode");
    let mut section = [0u8; 4];
    section.copy_from_slice(&bytes[..4]);
    assert_eq!(u32::from_le_bytes(section), ABILITY_SECTION_VERSION);
    assert_eq!(decode(&bytes), Some(packet));
    let mut wrong = bytes.clone();
    wrong[..4].copy_from_slice(&6u32.to_le_bytes());
    assert!(decode(&wrong).is_none(), "a section other than 7 is refused");
}

#[test]
fn predicted_ability_rolls_back_on_reject() {
    let (mut client, client_owner, grant) = bolt_app(30.0);
    let (mut server, server_owner, server_grant) = bolt_app(0.0);
    assert_eq!(grant, server_grant);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    let (intent, predicted) = intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant));
    assert!(predicted, "the client can afford the bolt");
    assert_eq!(mana(&client, client_owner), 20.0);
    assert!(effective_has(client.world(), client_owner, t("Cooldown.Bolt")));
    assert_eq!(predictor.pending_count(), 1);

    let mut link = AbilityLink::delayed(0xA11, 40);
    let outbound = predictor.intent_packet(grant, intent).expect("intent");
    assert!(link.send_up(outbound).is_empty(), "the delay holds the intent");
    let (up, down) = link.advance(39);
    assert!(
        up.is_empty() && down.is_empty(),
        "39 ms is short of the 40 ms delay"
    );
    let (up, _) = link.advance(1);
    assert_eq!(up.len(), 1, "the intent is released at 40 ms");
    let reply = authority
        .on_packet(server.world_mut(), server_owner, &up[0])
        .expect("reply");
    match decode(&reply).expect("section 7") {
        AbilityPacket::Reject {
            cause, intent: got, ..
        } => {
            assert_eq!(cause, RefusalCause::CannotAfford);
            assert_eq!(got, intent.0);
        }
        other => panic!("expected a reject, got {other:?}"),
    }
    assert_eq!(authority.rejects(), 1);
    assert_eq!(authority.accepts(), 0);
    assert_eq!(mana(&server, server_owner), 0.0, "a refusal does not charge");
    assert!(!effective_has(server.world(), server_owner, t("Cooldown.Bolt")));
    assert_eq!(
        ability_state(server.world(), server_owner, grant),
        Some(AbilityState::Ready)
    );

    assert!(link.send_down(reply).is_empty());
    let (_, down) = link.advance(40);
    assert_eq!(down.len(), 1);
    assert!(predictor.on_packet(client.world_mut(), client_owner, &down[0]));
    assert_eq!(predictor.rolled_back(), 1);
    assert_eq!(predictor.pending_count(), 0);
    assert_eq!(
        mana(&client, client_owner),
        30.0,
        "the predicted charge is restored"
    );
    assert!(!effective_has(client.world(), client_owner, t("Cooldown.Bolt")));
    assert_eq!(
        ability_state(client.world(), client_owner, grant),
        Some(AbilityState::Ready)
    );
    assert!(cooldown_remaining(&client, client_owner).is_none());
}

#[test]
fn ability_cooldown_reconciles_after_loss() {
    let (mut client, client_owner, grant) = bolt_app(30.0);
    let (mut server, server_owner, _) = bolt_app(30.0);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    authority.set_cooldown_extra_ticks(EXTRA_TICKS);
    let (intent, predicted) = intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant));
    assert!(predicted);
    let predicted_cd = cooldown_remaining(&client, client_owner).expect("predicted cooldown");

    let mut link = AbilityLink::delayed(0xC0, 0);
    link.set_down_loss(1.0);
    let outbound = predictor.intent_packet(grant, intent).expect("intent");
    let up = link.send_up(outbound);
    assert_eq!(up.len(), 1, "the uplink has no delay");
    let reply = authority
        .on_packet(server.world_mut(), server_owner, &up[0])
        .expect("accept");
    let server_cd = cooldown_remaining(&server, server_owner).expect("authority cooldown");
    assert_eq!(server_cd, predicted_cd + EXTRA_TICKS);
    assert!(
        link.send_down(reply.clone()).is_empty(),
        "the first replica is dropped"
    );
    assert_eq!(link.down_dropped(), 1);
    assert_eq!(cooldown_remaining(&client, client_owner), Some(predicted_cd));
    assert_eq!(predictor.reconciled(), 0);

    link.set_down_loss(0.0);
    let delivered = link.send_down(reply);
    assert_eq!(delivered.len(), 1, "the second replica is not dropped");
    assert!(predictor.on_packet(client.world_mut(), client_owner, &delivered[0]));
    assert_eq!(cooldown_remaining(&client, client_owner), Some(server_cd));
    assert_eq!(mana(&client, client_owner), mana(&server, server_owner));
    assert_eq!(mana(&client, client_owner), 20.0);
    assert!(effective_has(client.world(), client_owner, t("Cooldown.Bolt")));
    assert_eq!(predictor.pending_count(), 0);
    assert_eq!(predictor.confirmed(), 1);
    assert_eq!(predictor.reconciled(), 1);
    assert_eq!(authority.accepts(), 1);
}

#[test]
fn ability_spam_under_bad_wifi() {
    const SEED: u64 = 0xAB17_5EED;
    const ATTEMPTS: u32 = 48;
    let (mut client, client_owner, grant) = bolt_app(30.0);
    let (mut server, server_owner, _) = bolt_app(30.0);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    authority.set_cooldown_extra_ticks(8);
    let mut link = AbilityLink::bad_wifi(SEED);

    for _ in 0..ATTEMPTS {
        step(&mut client);
        step(&mut server);
        let (intent, predicted) =
            intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant));
        let outbound = predictor.intent_packet(grant, intent).expect("intent");
        let up_now = link.send_up(outbound);
        {
            let mut ends = Ends {
                authority: &mut authority,
                server: &mut server,
                server_owner,
                predictor: &mut predictor,
                client: &mut client,
                client_owner,
            };
            ingest(&mut link, up_now, Vec::new(), &mut ends);
        }
        if predicted {
            end(client.world_mut(), client_owner, grant).expect("end the predicted run");
        }
        let mut ends = Ends {
            authority: &mut authority,
            server: &mut server,
            server_owner,
            predictor: &mut predictor,
            client: &mut client,
            client_owner,
        };
        advance_link(&mut link, 16, &mut ends);
    }

    link.set_up_loss(0.0);
    link.set_down_loss(0.0);
    {
        let mut ends = Ends {
            authority: &mut authority,
            server: &mut server,
            server_owner,
            predictor: &mut predictor,
            client: &mut client,
            client_owner,
        };
        for _ in 0..40 {
            if link.pending() == 0 {
                break;
            }
            advance_link(&mut link, 16, &mut ends);
        }
    }
    let snapshot = authority
        .snapshot_packet(server.world(), server_owner, grant)
        .expect("snapshot");
    let now = link.send_down(snapshot);
    for packet in now {
        let _ = predictor.on_packet(client.world_mut(), client_owner, &packet);
    }
    {
        let mut ends = Ends {
            authority: &mut authority,
            server: &mut server,
            server_owner,
            predictor: &mut predictor,
            client: &mut client,
            client_owner,
        };
        for _ in 0..40 {
            if link.pending() == 0 {
                break;
            }
            advance_link(&mut link, 16, &mut ends);
        }
    }

    let client_mana = mana(&client, client_owner);
    let server_mana = mana(&server, server_owner);
    let client_cd = cooldown_remaining(&client, client_owner);
    let server_cd = cooldown_remaining(&server, server_owner);
    println!(
        "ability-spam bad-wifi seed={SEED:#x} attempts={ATTEMPTS} accepts={} rejects={} \
         rollbacks={} confirmed={} reconciled={} dropped={} pending_link={} mana={server_mana} \
         cd={server_cd:?}",
        authority.accepts(),
        authority.rejects(),
        predictor.rolled_back(),
        predictor.confirmed(),
        predictor.reconciled(),
        link.dropped(),
        link.pending(),
    );
    assert!(
        authority.accepts() >= 1,
        "the authority started at least one bolt"
    );
    assert!(link.dropped() >= 1, "bad-wifi dropped at least one datagram");
    assert_eq!(client_mana, server_mana, "cost reconciles");
    assert_eq!(server_mana, 30.0 - authority.accepts() as f32 * 10.0);
    assert_eq!(client_cd, server_cd, "cooldown remaining reconciles");
    assert_eq!(predictor.pending_count(), 0);
    assert_eq!(link.pending(), 0);
}

/// Two `OwnerPredicts` spends. `a` has the bolt cooldown; `b` is cost only, so both can be
/// predicted while `a` is still running. Each costs 10 mana.
fn two_spend(mana_value: f32) -> (App, Entity, GrantId, GrantId) {
    let mut app = new_app();
    let owner = {
        let attrs =
            Attributes::from_list([Attribute::new("mana", mana_value, 0.0, 100.0)]).expect("attributes");
        app.world_mut().spawn(attrs).id()
    };
    let mut cost = EffectAsset::new(Lifetime::Instant);
    cost.base_edits = vec![modifier("mana", ModOp::AddPre, -10.0)];
    let mut cd = EffectAsset::new(Lifetime::Timed(Magnitude::Const(4.0 / 60.0)));
    cd.status_tags = vec![t("Cooldown.Bolt")];
    {
        let mut assets = app.world_mut().resource_mut::<AbilityAssets>();
        assets.insert_effect("cost", cost);
        assets.insert_effect("cd", cd);
    }
    let mut ability_a = AbilityAsset::new("a");
    ability_a.cost = Some("cost".into());
    ability_a.cooldown = Some("cd".into());
    ability_a.run_site = RunSite::OwnerPredicts;
    let mut ability_b = AbilityAsset::new("b");
    ability_b.cost = Some("cost".into());
    ability_b.run_site = RunSite::OwnerPredicts;
    {
        let mut assets = app.world_mut().resource_mut::<AbilityAssets>();
        assets.insert_ability("a", ability_a);
        assets.insert_ability("b", ability_b);
    }
    let grant_a = grant_ability(app.world_mut(), owner, "a", GrantOptions::default()).expect("grant a");
    let grant_b = grant_ability(app.world_mut(), owner, "b", GrantOptions::default()).expect("grant b");
    (app, owner, grant_a, grant_b)
}

/// A cost-only `OwnerPredicts` spend, so a finished run can start again.
fn spend_app(mana_value: f32) -> (App, Entity, GrantId) {
    let mut app = new_app();
    let owner = {
        let attrs =
            Attributes::from_list([Attribute::new("mana", mana_value, 0.0, 100.0)]).expect("attributes");
        app.world_mut().spawn(attrs).id()
    };
    let mut cost = EffectAsset::new(Lifetime::Instant);
    cost.base_edits = vec![modifier("mana", ModOp::AddPre, -10.0)];
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_effect("cost", cost);
    let mut spend = AbilityAsset::new("spend");
    spend.cost = Some("cost".into());
    spend.run_site = RunSite::OwnerPredicts;
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_ability("spend", spend);
    let grant = grant_ability(app.world_mut(), owner, "spend", GrantOptions::default()).expect("grant");
    (app, owner, grant)
}

fn ability_tick(app: &App) -> u64 {
    app.world()
        .get_resource::<AbilityCounters>()
        .map_or(0, |c| c.tick)
}

fn effect_ids(app: &App, owner: Entity) -> Vec<u64> {
    app.world()
        .get::<AppliedEffects>(owner)
        .map(|list| list.list.iter().map(|effect| effect.id.0).collect())
        .unwrap_or_default()
}

/// Client predicted `a` then `b`. The authority accepted `a` (cooldown extended) and rejected `b`.
struct Diverged {
    client: App,
    client_owner: Entity,
    predictor: AbilityPredictor,
    server_mana: f32,
    server_cd: u32,
    accept: Vec<u8>,
    reject: Vec<u8>,
}

fn diverged_pair() -> Diverged {
    let (mut client, client_owner, grant_a, grant_b) = two_spend(100.0);
    let (mut server, server_owner, server_a, server_b) = two_spend(15.0);
    assert_eq!(grant_a, server_a);
    assert_eq!(grant_b, server_b);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    authority.set_cooldown_extra_ticks(EXTRA_TICKS);

    let (intent_a, predicted_a) =
        intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant_a));
    assert!(predicted_a, "the client can afford a");
    let predicted_cd = cooldown_remaining(&client, client_owner).expect("predicted cooldown");
    let (intent_b, predicted_b) =
        intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant_b));
    assert!(predicted_b, "b is a second grant and is not on a's cooldown");

    let up_a = predictor.intent_packet(grant_a, intent_a).expect("intent a");
    let up_b = predictor.intent_packet(grant_b, intent_b).expect("intent b");
    let accept = authority
        .on_packet(server.world_mut(), server_owner, &up_a)
        .expect("accept");
    let reject = authority
        .on_packet(server.world_mut(), server_owner, &up_b)
        .expect("reject");
    match decode(&accept).expect("section 7") {
        AbilityPacket::Effects { intent, .. } => assert_eq!(intent, intent_a.0),
        other => panic!("expected an effects replica, got {other:?}"),
    }
    match decode(&reject).expect("section 7") {
        AbilityPacket::Reject { cause, intent, .. } => {
            assert_eq!(cause, RefusalCause::CannotAfford);
            assert_eq!(intent, intent_b.0);
        }
        other => panic!("expected a reject, got {other:?}"),
    }
    let server_cd = cooldown_remaining(&server, server_owner).expect("authority cooldown");
    assert_eq!(server_cd, predicted_cd + EXTRA_TICKS);
    assert_eq!(mana(&server, server_owner), 5.0);
    assert_eq!(authority.accepts(), 1);
    assert_eq!(authority.rejects(), 1);
    Diverged {
        client,
        client_owner,
        predictor,
        server_mana: 5.0,
        server_cd,
        accept,
        reject,
    }
}

fn assert_matches_authority(pair: &Diverged) {
    assert_eq!(
        mana(&pair.client, pair.client_owner),
        pair.server_mana,
        "the accepted spend's cost stays reconciled"
    );
    assert_eq!(
        cooldown_remaining(&pair.client, pair.client_owner),
        Some(pair.server_cd),
        "the accepted spend's extended cooldown stays reconciled"
    );
}

/// ADR-10429: a dropped replica is repaired by the next one, and a reject drops that prediction
/// and every later one. A reject of `b` must not restore a snapshot that overwrites the replica
/// of the earlier accept `a`.
#[test]
fn later_reject_does_not_clobber_an_earlier_accept() {
    let mut pair = diverged_pair();
    assert!(
        pair.predictor
            .on_packet(pair.client.world_mut(), pair.client_owner, &pair.accept)
    );
    assert!(
        pair.predictor
            .on_packet(pair.client.world_mut(), pair.client_owner, &pair.reject)
    );
    assert_eq!(pair.predictor.rolled_back(), 1);
    assert_matches_authority(&pair);
}

/// The same contract when the reject arrives first. The earlier accept's replica is the "next"
/// replica and must still reconcile cost and cooldown.
#[test]
fn earlier_accept_reconciles_after_a_later_reject() {
    let mut pair = diverged_pair();
    assert!(
        pair.predictor
            .on_packet(pair.client.world_mut(), pair.client_owner, &pair.reject)
    );
    assert_eq!(pair.predictor.rolled_back(), 1);
    assert!(
        pair.predictor
            .on_packet(pair.client.world_mut(), pair.client_owner, &pair.accept),
        "an effects replica for an earlier accept still applies"
    );
    assert_matches_authority(&pair);
}

/// ADR-10429: intent 0 clears predictions that are already pending. A prediction made after that
/// snapshot still rolls back when the authority rejects it.
#[test]
fn full_snapshot_does_not_freeze_later_replies() {
    let (mut client, client_owner, grant) = bolt_app(30.0);
    let (mut server, server_owner, server_grant) = bolt_app(30.0);
    assert_eq!(grant, server_grant);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    let snap = authority
        .snapshot_packet(server.world(), server_owner, server_grant)
        .expect("snapshot");
    assert!(predictor.on_packet(client.world_mut(), client_owner, &snap));
    assert_eq!(mana(&client, client_owner), 30.0);
    assert_eq!(predictor.pending_count(), 0);

    server
        .world_mut()
        .get_entity_mut(server_owner)
        .expect("owner")
        .insert(AbilitiesLocked);
    let (intent, predicted) = intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant));
    assert!(predicted, "the client is not locked");
    assert_eq!(mana(&client, client_owner), 20.0);
    let outbound = predictor.intent_packet(grant, intent).expect("intent");
    let reply = authority
        .on_packet(server.world_mut(), server_owner, &outbound)
        .expect("reply");
    match decode(&reply).expect("section 7") {
        AbilityPacket::Reject { cause, .. } => assert_eq!(cause, RefusalCause::OwnerLocked),
        other => panic!("expected a reject, got {other:?}"),
    }
    assert!(predictor.on_packet(client.world_mut(), client_owner, &reply));
    assert_eq!(predictor.rolled_back(), 1);
    assert_eq!(predictor.pending_count(), 0);
    assert_eq!(
        mana(&client, client_owner),
        30.0,
        "the post-snapshot prediction rolls back"
    );
    assert!(cooldown_remaining(&client, client_owner).is_none());
}

/// ADR-10429: a repeated intent id returns the first reply and does not start the ability again.
/// The reply cache is finite; forgetting an old reply must not re-run it once the grant is ready.
#[test]
fn repeated_intent_keeps_its_first_reply() {
    let (mut server, owner, grant) = spend_app(100.0);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    let first_packet = encode(&AbilityPacket::Intent {
        entity_key: OWNER_KEY,
        grant: grant.0,
        intent: 1,
    })
    .expect("intent");
    let first = authority
        .on_packet(server.world_mut(), owner, &first_packet)
        .expect("accept");
    assert_eq!(authority.accepts(), 1);
    assert_eq!(mana(&server, owner), 90.0);
    end(server.world_mut(), owner, grant).expect("end");
    step(&mut server);
    assert_eq!(
        ability_state(server.world(), owner, grant),
        Some(AbilityState::Ready),
        "the run has finished, so a second start would be legal"
    );
    assert_eq!(mana(&server, owner), 90.0);

    for n in 2..4096u32 {
        let filler = encode(&AbilityPacket::Intent {
            entity_key: OWNER_KEY,
            grant: 99_999,
            intent: n,
        })
        .expect("filler");
        let _ = authority.on_packet(server.world_mut(), owner, &filler);
        let again = authority
            .on_packet(server.world_mut(), owner, &first_packet)
            .expect("replay");
        assert_eq!(
            again,
            first,
            "after {n} later intents the authority must resend the first reply (accepts={} mana={})",
            authority.accepts(),
            mana(&server, owner)
        );
        assert_eq!(
            authority.accepts(),
            1,
            "intent 1 is not started again after {n} later intents"
        );
        assert_eq!(
            mana(&server, owner),
            90.0,
            "intent 1 is not charged again after {n} later intents"
        );
    }
}

/// Restoring the pre-prediction `AbilityCounters` rewinds the world tick. A bystander's clock
/// must not jump backward when one owner's prediction is rejected.
#[test]
fn rollback_does_not_rewind_the_world_tick() {
    let (mut client, owner, grant) = bolt_app(30.0);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let (intent, predicted) = intent_of(predictor.predict_activate(client.world_mut(), owner, grant));
    assert!(predicted);
    step(&mut client);
    step(&mut client);
    let tick_before = ability_tick(&client);
    assert!(tick_before > 0);
    let reject = encode(&AbilityPacket::Reject {
        entity_key: OWNER_KEY,
        grant: grant.0,
        intent: intent.0,
        cause: RefusalCause::CannotAfford,
    })
    .expect("reject");
    assert!(predictor.on_packet(client.world_mut(), owner, &reject));
    assert_eq!(predictor.rolled_back(), 1);
    assert!(
        ability_tick(&client) >= tick_before,
        "a reject must not rewind AbilityCounters.tick (was {tick_before}, now {})",
        ability_tick(&client)
    );
}

/// Restoring `AbilityCounters::last_effect_id` reissues an id that is still live on a bystander.
/// Effect ids are never reused.
#[test]
fn rollback_does_not_reissue_a_live_effect_id() {
    let (mut client, owner, grant) = bolt_app(30.0);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let (intent, predicted) = intent_of(predictor.predict_activate(client.world_mut(), owner, grant));
    assert!(predicted);
    let other = {
        let attrs = Attributes::from_list([Attribute::new("mana", 10.0, 0.0, 100.0)]).expect("attributes");
        client.world_mut().spawn(attrs).id()
    };
    let other_effect = apply_effect(
        client.world_mut(),
        ApplyEffect::new("cd", other).from_source(other),
    )
    .expect("bystander effect");
    let other_id = other_effect.id.expect("the cooldown effect is live").0;
    let reject = encode(&AbilityPacket::Reject {
        entity_key: OWNER_KEY,
        grant: grant.0,
        intent: intent.0,
        cause: RefusalCause::CannotAfford,
    })
    .expect("reject");
    assert!(predictor.on_packet(client.world_mut(), owner, &reject));
    assert_eq!(predictor.rolled_back(), 1);
    assert!(
        effect_ids(&client, other).contains(&other_id),
        "the bystander's effect stays live"
    );
    for _ in 0..4 {
        let outcome = apply_effect(
            client.world_mut(),
            ApplyEffect::new("cd", owner).from_source(owner),
        )
        .expect("reapply");
        let id = outcome.id.expect("live effect").0;
        assert_ne!(
            id, other_id,
            "effect id {other_id} is still live on the bystander and must not be reissued"
        );
    }
}

/// A pulsing cooldown's phase is part of the live effect. After a replica, the same number of
/// further steps on each side must pulse the same number of times, including when the client
/// had already stepped ahead of the authority.
#[test]
fn predicted_pulses_follow_the_authority_clock() {
    let (mut client, client_owner, grant) = pulse_app(50.0);
    let (mut server, server_owner, server_grant) = pulse_app(50.0);
    assert_eq!(grant, server_grant);
    let mut predictor = AbilityPredictor::new(OWNER_KEY);
    let mut authority = AbilityAuthority::new(OWNER_KEY);
    let (intent, predicted) = intent_of(predictor.predict_activate(client.world_mut(), client_owner, grant));
    assert!(predicted);
    let outbound = predictor.intent_packet(grant, intent).expect("intent");
    let replica = authority
        .on_packet(server.world_mut(), server_owner, &outbound)
        .expect("accept");
    let period = server
        .world()
        .get::<AppliedEffects>(server_owner)
        .and_then(|list| list.list.iter().find(|effect| effect.asset == "regen"))
        .map(|effect| effect.period_ticks)
        .expect("pulse period");
    assert!(
        period >= 2,
        "the fixture's pulse period is {period}, need at least 2 ticks"
    );

    step(&mut client);
    assert!(predictor.on_packet(client.world_mut(), client_owner, &replica));
    let reconciled = mana(&client, client_owner);
    assert_eq!(
        reconciled,
        mana(&server, server_owner),
        "the replica matches before the follow-up"
    );

    for _ in 0..period - 1 {
        step(&mut client);
        step(&mut server);
    }
    let client_mana = mana(&client, client_owner);
    let server_mana = mana(&server, server_owner);
    assert_ne!(
        (client_mana, server_mana),
        (reconciled, reconciled),
        "the fixture must pulse on at least one side during the follow-up"
    );
    assert_eq!(
        client_mana, server_mana,
        "pulse phase follows the authority after a client that stepped ahead"
    );
}

fn pulse_app(mana_value: f32) -> (App, Entity, GrantId) {
    let mut app = new_app();
    let owner = {
        let attrs =
            Attributes::from_list([Attribute::new("mana", mana_value, 0.0, 100.0)]).expect("attributes");
        app.world_mut().spawn(attrs).id()
    };
    let mut regen = EffectAsset::new(Lifetime::Timed(Magnitude::Const(2.0)));
    regen.pulse = Some(Pulse {
        every: 0.5,
        on_apply: false,
    });
    regen.base_edits = vec![modifier("mana", ModOp::AddPre, 1.0)];
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_effect("regen", regen);
    let mut ability = AbilityAsset::new("regen");
    ability.cooldown = Some("regen".into());
    ability.run_site = RunSite::OwnerPredicts;
    app.world_mut()
        .resource_mut::<AbilityAssets>()
        .insert_ability("regen", ability);
    let grant = grant_ability(app.world_mut(), owner, "regen", GrantOptions::default()).expect("grant");
    (app, owner, grant)
}

/// `regia_net::socket::MAX_DATAGRAM_BYTES`. An ability section is one datagram on [`AbilityLink`].
const MAX_DATAGRAM_BYTES: usize = 2048;

/// `valid_attribute_name` refuses a longer name. The wire must not carry one.
const MAX_ATTRIBUTE_NAME_BYTES: usize = 48;

fn effects_section(attributes: u16, effects: u16) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&ABILITY_SECTION_VERSION.to_le_bytes());
    buf.push(3);
    buf.extend_from_slice(&OWNER_KEY.to_le_bytes());
    buf.extend_from_slice(&1u32.to_le_bytes());
    buf.extend_from_slice(&1u32.to_le_bytes());
    buf.extend_from_slice(&attributes.to_le_bytes());
    for i in 0..attributes {
        let name = format!("a{i}");
        buf.push(u8::try_from(name.len()).expect("name fits a length byte"));
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(&1f32.to_bits().to_le_bytes());
        buf.extend_from_slice(&1f32.to_bits().to_le_bytes());
    }
    buf.extend_from_slice(&effects.to_le_bytes());
    for i in 0..effects {
        let name = format!("e{i}");
        buf.push(u8::try_from(name.len()).expect("name fits a length byte"));
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.push(0);
    }
    buf
}

#[test]
fn ability_section_refuses_counts_above_the_entity_caps() {
    let too_many_attributes = u16::try_from(MAX_ATTRIBUTES_PER_ENTITY + 1).expect("fits u16");
    assert!(
        decode(&effects_section(too_many_attributes, 0)).is_none(),
        "more than MAX_ATTRIBUTES_PER_ENTITY attributes is not a valid section"
    );
    let too_many_effects = u16::try_from(MAX_EFFECTS_PER_ENTITY + 1).expect("fits u16");
    assert!(
        decode(&effects_section(0, too_many_effects)).is_none(),
        "more than MAX_EFFECTS_PER_ENTITY effects is not a valid section"
    );

    let attributes = (0..too_many_attributes)
        .map(|i| AttrReplica {
            name: format!("a{i}"),
            base: 1.0,
            current: 1.0,
        })
        .collect();
    assert!(
        encode(&AbilityPacket::Effects {
            entity_key: OWNER_KEY,
            grant: 1,
            intent: 1,
            attributes,
            effects: Vec::new(),
        })
        .is_none(),
        "encode refuses an attribute list one entity cannot hold"
    );
    let effects = (0..too_many_effects)
        .map(|i| EffectReplica {
            asset: format!("e{i}"),
            remaining_ticks: 1,
            stacks: 1,
            suspended: false,
        })
        .collect();
    assert!(
        encode(&AbilityPacket::Effects {
            entity_key: OWNER_KEY,
            grant: 1,
            intent: 1,
            attributes: Vec::new(),
            effects,
        })
        .is_none(),
        "encode refuses an effect list one entity cannot hold"
    );
}

#[test]
fn ability_section_refuses_non_finite_attributes_and_overlong_names() {
    let non_finite = AbilityPacket::Effects {
        entity_key: OWNER_KEY,
        grant: 1,
        intent: 1,
        attributes: vec![AttrReplica {
            name: "mana".into(),
            base: f32::NAN,
            current: f32::INFINITY,
        }],
        effects: Vec::new(),
    };
    assert!(
        encode(&non_finite).is_none(),
        "non-finite attribute values are not encodable"
    );

    let long_name = "a".repeat(MAX_ATTRIBUTE_NAME_BYTES + 1);
    let overlong = AbilityPacket::Effects {
        entity_key: OWNER_KEY,
        grant: 1,
        intent: 1,
        attributes: vec![AttrReplica {
            name: long_name,
            base: 1.0,
            current: 1.0,
        }],
        effects: Vec::new(),
    };
    assert!(
        encode(&overlong).is_none(),
        "an attribute name longer than {MAX_ATTRIBUTE_NAME_BYTES} bytes is refused"
    );
}

#[test]
fn ability_section_refuses_trailing_bytes() {
    let packet = AbilityPacket::Intent {
        entity_key: OWNER_KEY,
        grant: 1,
        intent: 1,
    };
    let mut bytes = encode(&packet).expect("intent");
    let canonical = bytes.clone();
    bytes.push(0xff);
    assert!(decode(&bytes).is_none(), "a byte after the section is refused");
    assert_eq!(decode(&canonical), Some(packet));
}

#[test]
fn ability_section_fits_in_one_datagram() {
    let name = "a".repeat(MAX_ATTRIBUTE_NAME_BYTES);
    let attributes = (0..MAX_ATTRIBUTES_PER_ENTITY)
        .map(|_| AttrReplica {
            name: name.clone(),
            base: 1.0,
            current: 1.0,
        })
        .collect();
    let packet = AbilityPacket::Effects {
        entity_key: OWNER_KEY,
        grant: 1,
        intent: 0,
        attributes,
        effects: Vec::new(),
    };
    let bytes = encode(&packet).expect("a full legal attribute list has a section");
    assert!(
        bytes.len() <= MAX_DATAGRAM_BYTES,
        "section is {} bytes; a regia_net endpoint reads at most {MAX_DATAGRAM_BYTES}",
        bytes.len()
    );
}

/// A legal list that does not fit in one datagram is several sections. Each fits, and joining
/// them rebuilds the packet. `encode` itself returns only the first section.
#[test]
fn ability_sections_round_trip_when_the_list_exceeds_one_datagram() {
    let name = "a".repeat(MAX_ATTRIBUTE_NAME_BYTES);
    let attributes: Vec<AttrReplica> = (0..MAX_ATTRIBUTES_PER_ENTITY)
        .map(|i| AttrReplica {
            name: name.clone(),
            base: i as f32,
            current: i as f32,
        })
        .collect();
    let path = "p".repeat(255);
    let effects: Vec<EffectReplica> = (0..MAX_EFFECTS_PER_ENTITY)
        .map(|i| EffectReplica {
            asset: path.clone(),
            remaining_ticks: u32::try_from(i).expect("fits u32"),
            stacks: 1,
            suspended: i.is_multiple_of(2),
        })
        .collect();
    let packet = AbilityPacket::Effects {
        entity_key: OWNER_KEY,
        grant: 7,
        intent: 3,
        attributes,
        effects,
    };
    let sections = encode_sections(&packet).expect("a legal list splits");
    assert!(
        sections.len() > 1,
        "64 long names and 128 long paths do not fit in one datagram"
    );
    for (i, section) in sections.iter().enumerate() {
        assert!(
            section.len() <= MAX_DATAGRAM_BYTES,
            "section {i} is {} bytes",
            section.len()
        );
        assert!(decode(section).is_some(), "section {i} is one legal datagram");
    }
    assert_eq!(join_sections(&sections), Some(packet));
}
