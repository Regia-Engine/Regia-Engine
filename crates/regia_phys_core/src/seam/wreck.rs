// SPDX-License-Identifier: MPL-2.0
//! Vehicle destruction at the controller-to-rigid-body boundary.

use super::Seam;
use crate::collide::response::DiscBody;
use crate::linalg::Transform;
use crate::wreck::VehicleWreck;
use crate::{BodyDef, BodyError};

impl Seam {
    /// Destroy the vehicle controller with this disc's entity id at a tick boundary. Both kinds
    /// of stand-in retire, including a driven body's anchor and motor. The wreck starts at the
    /// authoritative controller pose even when its motor lagged behind.
    ///
    /// Use the returned [`VehicleWreck::disc`] in the disc contact pass. The wreck and chunks
    /// participate in the seam's shared solver world. An unknown entity or invalid chunk batch
    /// leaves the controller, pending reactions and world intact.
    pub fn destroy_vehicle(
        &mut self,
        disc: &DiscBody,
        chunks: &[BodyDef],
    ) -> Result<VehicleWreck, BodyError> {
        let slot = self
            .controller_slot(disc.id)
            .ok_or(BodyError::InvalidDefinition)?;
        let controller = self.controllers[slot];
        let source = self
            .world
            .shape_id(controller.stand_in_body)
            .ok_or(BodyError::InvalidDefinition)?;
        let pose = Transform::new(controller.position, controller.rotation);
        let wreck = VehicleWreck::destroy_at(&mut self.world, source, disc, chunks, Some(pose))?;
        if let Some((anchor, _)) = controller.anchor {
            self.world.destroy_body(anchor);
        }
        self.controllers.remove(slot);
        self.controller_hulls.remove(slot);
        self.touches.retain(|&(a, b), _| a != disc.id && b != disc.id);
        // Preserve the last classification of surviving pairs, including custom hook decisions.
        if !self.kinds.is_empty() {
            let n = self.bodies.len();
            self.kinds.drain(slot * n..(slot + 1) * n);
        }
        self.install_veto();
        Ok(wreck)
    }
}
