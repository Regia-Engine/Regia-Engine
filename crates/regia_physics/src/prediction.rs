// SPDX-License-Identifier: MPL-2.0
//! Client-side prediction with rewind on a Physics v2 world (`regia_phys_core::predict`,
//! `book/agents/physics-prediction.md`, ADR-14720).
//!
//! [`PhysicsPrediction`] is an ECS [`Resource`] that owns a `regia_phys_core` [`World`], a
//! [`Predictor`] over it and a [`CorrectionSmoother`] for the drawn poses. The host steps it once per
//! fixed tick with that tick's commands, hands it authoritative states as they arrive, and draws the
//! bound entities through [`PhysicsPrediction::display`] so a correction blends in instead of
//! popping.
//!
//! Prediction needs a backend that can save and restore its whole state bit for bit. The Physics v2
//! core can; the default `rapier3d` [`PhysicsWorld`](crate::PhysicsWorld) cannot, so asking for it
//! answers [`PredictionFacadeError::UnsupportedBackend`] (`unsupported_backend`).

use regia_ecs::prelude::*;
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::predict::{
    Authority, BodyState, PredictError, PredictionSettings, PredictionStats, Predictor, ReconcileReport,
};
use regia_phys_core::smoothing::{Correction, CorrectionSmoother, SmoothingSettings, SmoothingStats};
use regia_phys_core::world::{BodyId, World};
use regia_phys_core::world_snapshot::WorldCommand;

/// The physics backend a prediction would run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictionBackend {
    /// The Physics v2 core (`regia_phys_core`): supported.
    PhysCore,
    /// The default `rapier3d` world: its state cannot be saved and restored bit for bit, so it cannot
    /// be rewound.
    Rapier,
}

impl PredictionBackend {
    /// Stable name for logs and the agent protocol.
    pub const fn name(self) -> &'static str {
        match self {
            PredictionBackend::PhysCore => "phys_core",
            PredictionBackend::Rapier => "rapier",
        }
    }
}

/// Why a [`PhysicsPrediction`] call failed.
#[derive(Clone, Debug, PartialEq)]
pub enum PredictionFacadeError {
    /// The backend cannot be predicted.
    UnsupportedBackend(PredictionBackend),
    /// The smoothing settings were rejected.
    InvalidSmoothing,
    /// The entity has no bound body.
    UnboundEntity(Entity),
    /// The body is already bound to another entity.
    BodyAlreadyBound(BodyId),
    /// No recorded state for the entity's body `ticks_ago` ticks back.
    NoRecordedState {
        /// The tick asked for.
        tick: u64,
    },
    /// The core predictor refused.
    Predict(PredictError),
}

impl PredictionFacadeError {
    /// Stable machine code.
    pub const fn code(&self) -> &'static str {
        match self {
            PredictionFacadeError::UnsupportedBackend(_) => "unsupported_backend",
            PredictionFacadeError::InvalidSmoothing => "invalid_smoothing",
            PredictionFacadeError::UnboundEntity(_) => "unbound_entity",
            PredictionFacadeError::BodyAlreadyBound(_) => "body_already_bound",
            PredictionFacadeError::NoRecordedState { .. } => "no_recorded_state",
            PredictionFacadeError::Predict(e) => e.code(),
        }
    }
}

impl std::fmt::Display for PredictionFacadeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PredictionFacadeError::UnsupportedBackend(b) => write!(
                f,
                "the {} backend cannot be predicted: it cannot save and restore its state bit for bit",
                b.name()
            ),
            PredictionFacadeError::InvalidSmoothing => write!(f, "invalid smoothing settings"),
            PredictionFacadeError::UnboundEntity(e) => write!(f, "entity {e:?} has no predicted body"),
            PredictionFacadeError::BodyAlreadyBound(b) => {
                write!(f, "body {} is already bound to an entity", b.index())
            }
            PredictionFacadeError::NoRecordedState { tick } => {
                write!(f, "no recorded state at tick {tick}")
            }
            PredictionFacadeError::Predict(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PredictionFacadeError {}

impl From<PredictError> for PredictionFacadeError {
    fn from(e: PredictError) -> Self {
        PredictionFacadeError::Predict(e)
    }
}

/// Counters for overlays, logs and `physics.prediction_stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PredictionFacadeStats {
    /// Rewind window in ticks.
    pub window_ticks: u32,
    /// The core predictor's counters.
    pub core: PredictionStats,
    /// Largest position error the last reconcile found, meters.
    pub max_error_last: f32,
    /// The smoother's counters (snaps, whether the snap budget is exceeded).
    pub smoothing: SmoothingStats,
}

/// A predicted Physics v2 world for the ECS; see the [module docs](self).
#[derive(Resource)]
pub struct PhysicsPrediction {
    /// The predicted world. Step it only through [`PhysicsPrediction::step`]; other changes between
    /// steps are not recorded and a rewind would lose them.
    pub world: World,
    predictor: Predictor,
    smoother: CorrectionSmoother,
    /// Entity to body bindings, sorted by entity bits.
    bindings: Vec<(Entity, BodyId)>,
    last_report: Option<ReconcileReport>,
}

impl PhysicsPrediction {
    /// A prediction over `world` on `backend`. Only [`PredictionBackend::PhysCore`] is supported.
    pub fn new(
        backend: PredictionBackend,
        world: World,
        settings: PredictionSettings,
        smoothing: SmoothingSettings,
    ) -> Result<Self, PredictionFacadeError> {
        if backend != PredictionBackend::PhysCore {
            return Err(PredictionFacadeError::UnsupportedBackend(backend));
        }
        let predictor = Predictor::new(settings)?;
        let smoother = CorrectionSmoother::new(smoothing).ok_or(PredictionFacadeError::InvalidSmoothing)?;
        Ok(Self {
            world,
            predictor,
            smoother,
            bindings: Vec::new(),
            last_report: None,
        })
    }

    /// The core predictor (settings, history, corrections and replayed events of the last reconcile).
    pub fn predictor(&self) -> &Predictor {
        &self.predictor
    }

    /// Bind `entity` to `body` and track the body. Rebinding an entity moves it to the new body.
    pub fn bind(&mut self, entity: Entity, body: BodyId) -> Result<(), PredictionFacadeError> {
        if self.bindings.iter().any(|(e, b)| *b == body && *e != entity) {
            return Err(PredictionFacadeError::BodyAlreadyBound(body));
        }
        let mut tracked: Vec<BodyId> = self.predictor.tracked().to_vec();
        if let Err(at) = tracked.binary_search(&body) {
            tracked.insert(at, body);
        }
        self.predictor.track_bodies(&self.world, &tracked)?;
        match self
            .bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
        {
            Ok(at) => self.bindings[at].1 = body,
            Err(at) => self.bindings.insert(at, (entity, body)),
        }
        Ok(())
    }

    /// Remove `entity`'s binding; its body stays tracked. Returns the body it was bound to.
    pub fn unbind(&mut self, entity: Entity) -> Option<BodyId> {
        let at = self
            .bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
            .ok()?;
        let (_, body) = self.bindings.remove(at);
        self.smoother.remove(entity.to_bits());
        Some(body)
    }

    /// The body bound to `entity`.
    pub fn body_of(&self, entity: Entity) -> Option<BodyId> {
        self.bindings
            .binary_search_by_key(&entity.to_bits(), |(e, _)| e.to_bits())
            .ok()
            .map(|at| self.bindings[at].1)
    }

    /// The entity bound to `body`.
    pub fn entity_of(&self, body: BodyId) -> Option<Entity> {
        self.bindings.iter().find(|(_, b)| *b == body).map(|(e, _)| *e)
    }

    /// The bindings, sorted by entity bits.
    pub fn bindings(&self) -> &[(Entity, BodyId)] {
        &self.bindings
    }

    /// Apply `commands` and step the world one tick, recording it for rewinds.
    pub fn step(&mut self, commands: &[WorldCommand]) -> Result<(), PredictionFacadeError> {
        let tick = self.world.step_count();
        self.predictor.step(&mut self.world, tick, commands)?;
        Ok(())
    }

    /// Reconcile an authoritative state for `tick`; every bound body the reconcile moved hands its
    /// error to the smoother.
    pub fn reconcile(
        &mut self,
        tick: u64,
        authority: Authority<'_>,
    ) -> Result<ReconcileReport, PredictionFacadeError> {
        let report = self.predictor.reconcile(&mut self.world, tick, authority)?;
        for c in self.predictor.corrections() {
            let Some(entity) = self.bindings.iter().find(|(_, b)| *b == c.id).map(|(e, _)| *e) else {
                continue;
            };
            let id = entity.to_bits();
            let shown = self.smoother.display(id, c.shown_before);
            let _: Correction = self.smoother.correct(id, shown, c.corrected_after);
        }
        self.last_report = Some(report);
        Ok(report)
    }

    /// Development hook: reconcile a fabricated authority that moves `entity`'s body by `offset` at
    /// the tick `ticks_ago` before the present, as if the server had disagreed by that much.
    pub fn inject_error(
        &mut self,
        entity: Entity,
        ticks_ago: u64,
        offset: Vec3,
    ) -> Result<ReconcileReport, PredictionFacadeError> {
        let body = self
            .body_of(entity)
            .ok_or(PredictionFacadeError::UnboundEntity(entity))?;
        let present = self.world.step_count();
        let tick = present.saturating_sub(ticks_ago);
        let mut state: BodyState = self
            .predictor
            .recorded(tick, body)
            .ok_or(PredictionFacadeError::NoRecordedState { tick })?;
        state.position += offset;
        self.reconcile(tick, Authority::Bodies(&[(body, state)]))
    }

    /// Advance the presentation clock by a frame's `dt` seconds so smoothed errors bleed off.
    pub fn advance_presentation(&mut self, dt: f32) {
        self.smoother.advance(dt);
    }

    /// The pose to draw for `entity`: the simulated pose plus the remaining smoothed error. `None` for
    /// an unbound entity.
    pub fn display(&self, entity: Entity) -> Option<Transform> {
        let body = self.body_of(entity)?;
        if !self.world.is_alive(body) {
            return None;
        }
        Some(
            self.smoother
                .display(entity.to_bits(), self.world.transform(body)),
        )
    }

    /// The last reconcile's report.
    pub fn last_report(&self) -> Option<ReconcileReport> {
        self.last_report
    }

    /// Counters for overlays, logs and the agent protocol.
    pub fn stats(&self) -> PredictionFacadeStats {
        PredictionFacadeStats {
            window_ticks: self.predictor.settings().window_ticks,
            core: self.predictor.stats(),
            max_error_last: self.predictor.last_error().position,
            smoothing: self.smoother.stats(),
        }
    }
}
