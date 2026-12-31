// SPDX-License-Identifier: MPL-2.0
//! Run grants for the games the editor starts.
//!
//! A game accepts its project token as an assistant's credential, under the project's seat. The
//! maker's own panels (the remote Inspector, the Game tab's free camera, asset pushes, the profiler)
//! need more than the assist seat gives, so each game the editor starts gets a random grant in its
//! environment ([`regia_agent::automation`]). The grant stays in this process, keyed by the game's
//! agent directory, and is never written to a file. A runtime the editor did not start is reached
//! with the token in its agent directory.
//!
//! An editor method that forwards an edit to such a game must refuse an assistant that the seat does
//! not let edit: [`refuse_assistant_edit`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use regia_agent::client::{Client, ClientError};
use regia_agent::protocol::RpcError;
use regia_agent::seat::{AssistantContext, Seat};
use regia_ecs::prelude::*;

/// The grants of this process's games by agent directory. A later launch into a directory replaces
/// its grant.
static GRANTS: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Mutex::default);

fn grants() -> MutexGuard<'static, HashMap<PathBuf, String>> {
    GRANTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hands `cmd`, a game that advertises its agent in `agent_dir`, a new run grant.
pub(crate) fn issue(cmd: &mut Command, agent_dir: &Path) {
    let token = regia_agent::endpoint::new_token();
    regia_core::privacy::add_secret(&token);
    cmd.env("REGIA_AUTOMATION_TOKEN", &token)
        .env("REGIA_AUTOMATION_METHODS", "*");
    grants().insert(agent_dir.to_path_buf(), token);
}

/// Connects to the runtime advertised in `dir`: with the grant of the game started there, else (no
/// grant, or the game no longer takes it) with the directory's own token.
///
/// # Errors
/// A message when the directory has no endpoint yet or the connection fails.
pub(crate) fn connect(dir: &Path) -> Result<Client, String> {
    let (endpoint, token) =
        regia_agent::endpoint::read(dir).map_err(|e| format!("no endpoint in {} yet: {e}", dir.display()))?;
    let grant = grants().get(dir).cloned();
    if let Some(grant) = grant
        && let Ok(client) = Client::connect(&endpoint.url, &grant)
    {
        return Ok(client);
    }
    Client::connect(&endpoint.url, &token).map_err(|e| e.to_string())
}

/// Whether a call failed because the game ended the grant (its seat was lowered): the connection is
/// of no more use, and a new one falls back to the directory's token.
pub(crate) fn grant_ended(error: &ClientError) -> bool {
    matches!(error, ClientError::Rpc(rpc) if rpc.code == regia_agent::protocol::PERMISSION_DENIED
        && rpc.data.as_ref().is_some_and(|d| d["code"] == "seat_grant_revoked"))
}

/// Refuses an assistant's edit of a running game under the assist seat, with the error the game
/// itself gives an assistant's direct edit.
///
/// # Errors
/// `seat_staging_unsupported`.
pub(crate) fn refuse_assistant_edit(world: &mut World) -> Result<(), RpcError> {
    if world.contains_resource::<AssistantContext>() && regia_agent::seat::current(world) != Seat::Drive {
        return Err(regia_agent::seat::error(
            "seat_staging_unsupported",
            "An edit of a running game cannot be staged as an editor proposal",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(cmd: &Command, key: &str) -> Option<String> {
        cmd.get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v?.to_str().map(str::to_owned))
    }

    #[test]
    fn each_launch_gets_its_own_grant() {
        let dir = regia_test_utils::unique_temp_dir("launch-grant");
        let mut first = Command::new("game");
        issue(&mut first, &dir);
        let token = env(&first, "REGIA_AUTOMATION_TOKEN").expect("grant");
        // The form a game accepts: 64 hexadecimal digits.
        assert!(token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(env(&first, "REGIA_AUTOMATION_METHODS").as_deref(), Some("*"));
        assert_eq!(grants().get(&dir), Some(&token));

        let mut second = Command::new("game");
        issue(&mut second, &dir);
        let next = env(&second, "REGIA_AUTOMATION_TOKEN").expect("grant");
        assert_ne!(next, token);
        assert_eq!(grants().get(&dir), Some(&next));
        let files = std::fs::read_dir(&dir).expect("agent directory").count();
        assert_eq!(files, 0, "no grant on disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_assistant_without_the_drive_seat_is_refused() {
        let root = regia_test_utils::unique_temp_dir("launch-grant-seat");
        std::fs::create_dir_all(&root).expect("root");
        for (seat, refused) in [("assist", true), ("drive", false)] {
            std::fs::write(root.join("Regia.toml"), format!("[agent]\nseat = {seat:?}\n")).expect("manifest");
            let mut world = World::new();
            world.insert_resource(regia_agent::AgentSettings {
                project_dir: Some(root.clone()),
            });
            assert!(refuse_assistant_edit(&mut world).is_ok(), "the maker, {seat}");
            world.insert_resource(AssistantContext { id: 1 });
            let answer = refuse_assistant_edit(&mut world);
            assert_eq!(answer.is_err(), refused, "an assistant, {seat}");
            if let Err(error) = answer {
                assert_eq!(error.data.expect("data")["code"], "seat_staging_unsupported");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
