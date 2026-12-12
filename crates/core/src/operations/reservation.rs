use super::{LocalInspection, OperationRuntime};
use crate::{ApiError, ProfileId};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

type InspectionResult = Result<LocalInspection, ApiError>;
type Handoff = (ProfileMutationGuard, InspectionResult);

enum Slot {
    #[cfg(feature = "flux")]
    Inspecting,
    Claimed(oneshot::Sender<Handoff>),
    Exclusive,
}

#[derive(Clone, Default)]
pub(super) struct Reservations(Arc<Mutex<HashMap<ProfileId, Slot>>>);

pub(crate) struct ProfileMutationGuard {
    profiles: Reservations,
    id: Option<ProfileId>,
}

impl Drop for ProfileMutationGuard {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.profiles.0.lock().unwrap().remove(id);
        }
    }
}

#[cfg(feature = "flux")]
impl ProfileMutationGuard {
    /// Transfer the inspection and the lock together. No writer can slip
    /// between the last file check and starting the game.
    pub(crate) fn finish_inspection(mut self, result: InspectionResult) {
        let waiter = {
            let mut slots = self.profiles.0.lock().unwrap();
            let id = self.id.as_ref().unwrap();
            if let Some(slot @ Slot::Claimed(_)) = slots.get_mut(id) {
                std::mem::replace(slot, Slot::Exclusive)
            } else {
                // Release atomically, without ever reporting an idle inspection as busy.
                slots.remove(id);
                self.id = None;
                return;
            }
        };
        if let Slot::Claimed(waiter) = waiter {
            let _ = waiter.send((self, result));
        }
    }
}

impl Slot {
    fn available(&self) -> bool {
        match self {
            #[cfg(feature = "flux")]
            Self::Inspecting => true,
            Self::Claimed(waiter) => waiter.is_closed(),
            Self::Exclusive => false,
        }
    }
}

fn busy() -> ApiError {
    ApiError::new("profile_busy", "This profile is already in use.")
}

impl OperationRuntime {
    fn guard(&self, id: ProfileId) -> ProfileMutationGuard {
        ProfileMutationGuard {
            profiles: self.profiles.clone(),
            id: Some(id),
        }
    }

    /// Repeated checks share a single worker. Only a launch or a mutation
    /// needs to take ownership when that worker finishes.
    #[cfg(feature = "flux")]
    pub(crate) fn begin_inspection(
        &self,
        id: &str,
    ) -> Result<Option<ProfileMutationGuard>, ApiError> {
        let mut profiles = self.profiles.0.lock().unwrap();
        match profiles.entry(id.to_owned()) {
            Entry::Vacant(slot) => {
                slot.insert(Slot::Inspecting);
                Ok(Some(self.guard(id.to_owned())))
            }
            Entry::Occupied(slot) if slot.get().available() => Ok(None),
            _ => Err(busy()),
        }
    }

    pub(crate) async fn reserve_for_action(
        &self,
        id: ProfileId,
    ) -> Result<(ProfileMutationGuard, Option<InspectionResult>), ApiError> {
        let receiver = {
            let mut profiles = self.profiles.0.lock().unwrap();
            match profiles.entry(id.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(Slot::Exclusive);
                    return Ok((self.guard(id), None));
                }
                Entry::Occupied(mut slot) if slot.get().available() => {
                    let (send, receive) = oneshot::channel();
                    slot.insert(Slot::Claimed(send));
                    receive
                }
                _ => return Err(busy()),
            }
        };
        let (guard, result) = receiver
            .await
            .map_err(|_| ApiError::new("local_check", "The file check stopped. Try again."))?;
        Ok((guard, Some(result)))
    }
}
