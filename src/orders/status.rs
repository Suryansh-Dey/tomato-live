//! The order state machine: which moves exist, and who may make them.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::Role;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "text", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    Placed,
    Accepted,
    Ready,
    PickedUp,
    Delivered,
    Cancelled,
}

use Status::*;

impl Status {
    pub const ALL: [Self; 6] = [Placed, Accepted, Ready, PickedUp, Delivered, Cancelled];

    pub fn as_str(self) -> &'static str {
        match self {
            Placed => "PLACED",
            Accepted => "ACCEPTED",
            Ready => "READY",
            PickedUp => "PICKED_UP",
            Delivered => "DELIVERED",
            Cancelled => "CANCELLED",
        }
    }

    /// Reads `PICKED_UP`, and also `picked-up` or `Picked Up`.
    pub fn parse(text: &str) -> Option<Self> {
        let name = text.trim().to_ascii_uppercase().replace(['-', ' '], "_");
        let name = if name == "CANCELED" { "CANCELLED" } else { &name };
        Self::ALL.into_iter().find(|status| status.as_str() == name)
    }

    /// Every legal move. Anything not here is refused. Once a rider has the food, the order can
    /// only be delivered.
    pub fn next(self) -> &'static [Self] {
        match self {
            Placed => &[Accepted, Cancelled],
            Accepted => &[Ready, Cancelled],
            Ready => &[PickedUp, Cancelled],
            PickedUp => &[Delivered],
            Delivered | Cancelled => &[],
        }
    }

    pub fn can_become(self, to: Self) -> bool {
        self.next().contains(&to)
    }

    pub fn is_final(self) -> bool {
        self.next().is_empty()
    }
}

/// Whether someone with this role, and a part in the order, may make a legal move.
pub fn may_move(role: Role, from: Status, to: Status) -> bool {
    match role {
        Role::Admin => true,
        Role::Restaurant => matches!(to, Accepted | Ready | Cancelled),
        Role::Rider => matches!(to, PickedUp | Delivered),
        // Once the food is ready, the kitchen has done its work: only it or an admin may cancel.
        Role::Customer => to == Cancelled && matches!(from, Placed | Accepted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_documented_moves_are_legal() {
        let legal = [
            (Placed, Accepted),
            (Placed, Cancelled),
            (Accepted, Ready),
            (Accepted, Cancelled),
            (Ready, PickedUp),
            (Ready, Cancelled),
            (PickedUp, Delivered),
        ];
        for from in Status::ALL {
            for to in Status::ALL {
                assert_eq!(from.can_become(to), legal.contains(&(from, to)), "{from:?} -> {to:?}");
            }
        }
    }

    #[test]
    fn nothing_leaves_a_final_state() {
        assert!(Delivered.is_final() && Cancelled.is_final());
        assert!(!PickedUp.is_final());
    }

    #[test]
    fn each_role_moves_its_own_part() {
        assert!(may_move(Role::Restaurant, Accepted, Ready));
        assert!(!may_move(Role::Restaurant, Ready, PickedUp));
        assert!(may_move(Role::Rider, Ready, PickedUp));
        assert!(!may_move(Role::Rider, Ready, Cancelled));
        assert!(may_move(Role::Customer, Accepted, Cancelled));
        assert!(!may_move(Role::Customer, Ready, Cancelled));
        assert!(!may_move(Role::Customer, Accepted, Ready));
    }

    #[test]
    fn statuses_are_read_in_any_case() {
        for text in ["PICKED_UP", "picked_up", "Picked Up", "picked-up"] {
            assert_eq!(Status::parse(text), Some(PickedUp));
        }
        assert_eq!(Status::parse("canceled"), Some(Cancelled));
        assert_eq!(Status::parse("COOKING"), None);
    }
}
