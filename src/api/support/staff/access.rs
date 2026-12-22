use aide::{generate::GenContext, openapi::Operation, operation::OperationInput};
use axum::{
	extract::FromRequestParts,
	http::request::Parts,
	response::{IntoResponse, Response}
};
use entities::{
	prelude::*,
	sea_orm_active_enums::{SupportAssignment, SupportAuthorKind},
	support_issues,
	support_messages,
	support_projects,
	support_ticket_issues,
	support_tickets,
	user
};
use schemars::JsonSchema;
use sea_orm::{
	ColumnTrait,
	Condition,
	ConnectionTrait,
	DbErr,
	EntityTrait,
	PaginatorTrait,
	QueryFilter,
	QuerySelect,
	QueryTrait,
	Select,
	sea_query::Expr
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::{
	ApiState,
	permissions::{Caller, Require, has, perm},
	support::{SupportError, SupportResult},
	v0::account::AuthenticatedPlayer
};

pub(in crate::api) const APPEAL: &str = "appeal";

#[derive(Debug, Clone)]
pub(in crate::api) struct SupportStaff {
	pub(in crate::api) user: user::Model,
	pub(in crate::api) bits: u64
}

impl SupportStaff {
	pub(in crate::api) fn holds(&self, bit: u64) -> bool { has(self.bits, bit) }

	pub(in crate::api) fn full_view(&self) -> bool {
		self.holds(perm::VIEW_SUPPORT) || self.holds(perm::MANAGE_SUPPORT)
	}

	pub(in crate::api) fn sees_appeals(&self) -> bool { self.holds(perm::VIEW_REPORTS) }

	pub(in crate::api) async fn ticket_access(
		&self,
		db: &impl ConnectionTrait,
		ticket: &support_tickets::Model
	) -> Result<Option<TicketAccess>, DbErr> {
		if ticket.category.as_deref() == Some(APPEAL) && !self.sees_appeals() {
			return Ok(None);
		}
		let maintainer =
			self.holds(perm::SUPPORT_DEV) && maintains(db, self.user.id, ticket).await?;
		let access = TicketAccess {
			full_view: self.full_view(),
			manage: self.holds(perm::MANAGE_SUPPORT),
			maintainer
		};
		Ok((access.full_view || access.maintainer).then_some(access))
	}

	pub(in crate::api) async fn require(
		&self,
		db: &impl ConnectionTrait,
		ticket: &support_tickets::Model,
		need: Need
	) -> SupportResult<TicketAccess> {
		let access = self
			.ticket_access(db, ticket)
			.await?
			.ok_or(SupportError::NotFound)?;
		let allowed = match need {
			Need::Read => true,
			Need::Note => access.can_note(),
			Need::Manage => access.manage
		};
		if allowed {
			Ok(access)
		} else {
			Err(SupportError::Forbidden(
				"You don't have permission to do that on this ticket"
			))
		}
	}

	pub(in crate::api) async fn list_scope(
		&self,
		db: &impl ConnectionTrait
	) -> Result<Option<Condition>, DbErr> {
		let mut scope = Condition::all();
		if !self.sees_appeals() {
			scope = scope.add(
				Condition::any()
					.add(support_tickets::Column::Category.is_null())
					.add(support_tickets::Column::Category.ne(APPEAL))
			);
		}
		if self.full_view() {
			return Ok(Some(scope));
		}
		if !self.holds(perm::SUPPORT_DEV) {
			return Ok(None);
		}
		let projects = maintained_projects(db, self.user.id).await?;
		if projects.is_empty() {
			return Ok(None);
		}
		Ok(Some(scope.add(maintainer_condition(self.user.id, projects))))
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Need {
	Read,
	Note,
	Manage
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) struct TicketAccess {
	pub(in crate::api) full_view: bool,
	pub(in crate::api) manage: bool,
	pub(in crate::api) maintainer: bool
}

impl TicketAccess {
	pub(in crate::api) fn can_note(&self) -> bool { self.manage || self.maintainer }

	pub(in crate::api) fn redacted(&self) -> bool { !self.full_view }
}

pub(in crate::api) async fn maintained_projects(
	db: &impl ConnectionTrait,
	user_id: i32
) -> Result<Vec<Uuid>, DbErr> {
	SupportProjects::find()
		.select_only()
		.column(support_projects::Column::Id)
		.filter(Expr::cust_with_values(
			"$1 = ANY(support_projects.maintainer_ids)",
			[user_id]
		))
		.into_tuple()
		.all(db)
		.await
}

fn written_by(user_id: i32) -> Select<SupportMessages> {
	SupportMessages::find()
		.filter(support_messages::Column::AuthorKind.eq(SupportAuthorKind::Staff))
		.filter(support_messages::Column::AuthorUserId.eq(user_id))
}

fn maintainer_condition(user_id: i32, projects: Vec<Uuid>) -> Condition {
	let linked = SupportTicketIssues::find()
		.select_only()
		.column(support_ticket_issues::Column::TicketId)
		.inner_join(SupportIssues)
		.filter(support_issues::Column::ProjectId.is_in(projects.clone()))
		.into_query();
	let written = written_by(user_id)
		.select_only()
		.column(support_messages::Column::TicketId)
		.into_query();
	Condition::any()
		.add(
			Condition::all()
				.add(Expr::cust_with_values(
					"support_tickets.project_ids && $1::uuid[]",
					[projects]
				))
				.add(
					Condition::any()
						.add(support_tickets::Column::EscalatedAt.is_not_null())
						.add(support_tickets::Column::Id.in_subquery(written))
				)
		)
		.add(support_tickets::Column::Id.in_subquery(linked))
}

async fn maintains(
	db: &impl ConnectionTrait,
	user_id: i32,
	ticket: &support_tickets::Model
) -> Result<bool, DbErr> {
	let projects = maintained_projects(db, user_id).await?;
	if projects.is_empty() {
		return Ok(false);
	}
	if ticket.project_ids.iter().any(|id| projects.contains(id)) {
		if ticket.escalated_at.is_some() {
			return Ok(true);
		}
		let wrote = written_by(user_id)
			.filter(support_messages::Column::TicketId.eq(ticket.id))
			.count(db)
			.await?;
		if wrote > 0 {
			return Ok(true);
		}
	}
	let linked = SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket.id))
		.filter(support_issues::Column::ProjectId.is_in(projects))
		.count(db)
		.await?;
	Ok(linked > 0)
}

pub(in crate::api) async fn maintainers_of(
	db: &impl ConnectionTrait,
	ticket: &support_tickets::Model
) -> Result<Vec<i32>, DbErr> {
	let linked: Vec<Option<Uuid>> = SupportTicketIssues::find()
		.inner_join(SupportIssues)
		.select_only()
		.column(support_issues::Column::ProjectId)
		.filter(support_ticket_issues::Column::TicketId.eq(ticket.id))
		.into_tuple()
		.all(db)
		.await?;
	let mut projects: Vec<Uuid> = linked.into_iter().flatten().collect();
	if ticket.escalated_at.is_some() {
		projects.extend(ticket.project_ids.iter().copied());
	}
	if projects.is_empty() {
		return Ok(Vec::new());
	}
	let mut ids: Vec<i32> = SupportProjects::find()
		.filter(support_projects::Column::Id.is_in(projects))
		.all(db)
		.await?
		.into_iter()
		.flat_map(|project| project.maintainer_ids)
		.collect();
	ids.sort_unstable();
	ids.dedup();
	Ok(ids)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum Ownership {
	Agent,
	UpForGrabs,
	Claimed,
	Assigned,
	Mine,
	Stale,
	Escalated
}

pub(in crate::api) fn ownership_of(ticket: &support_tickets::Model) -> Ownership {
	match ticket.assignment {
		Some(SupportAssignment::Agent) => Ownership::Agent,
		Some(SupportAssignment::Claimed) if ticket.assignee_id.is_some() =>
			Ownership::Claimed,
		Some(SupportAssignment::Assigned) if ticket.assignee_id.is_some() =>
			Ownership::Assigned,
		_ => Ownership::UpForGrabs
	}
}

pub(in crate::api) fn owner_of(ticket: &support_tickets::Model) -> Option<i32> {
	match ownership_of(ticket) {
		Ownership::Claimed | Ownership::Assigned => ticket.assignee_id,
		_ => None
	}
}

pub(in crate::api) struct StaffGate<const ANY: u64>(pub(in crate::api) SupportStaff);

impl<const ANY: u64> OperationInput for StaffGate<ANY> {
	fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
		AuthenticatedPlayer::operation_input(ctx, operation);
		operation
			.extensions
			.insert("x-required-any-permission".into(), ANY.to_string().into());
		operation.extensions.insert("x-player-only".into(), true.into());
	}
}

impl<const ANY: u64> FromRequestParts<ApiState> for StaffGate<ANY> {
	type Rejection = Response;

	async fn from_request_parts(
		parts: &mut Parts,
		state: &ApiState
	) -> Result<Self, Self::Rejection> {
		let Require(caller, bits) =
			Require::<0>::from_request_parts(parts, state).await?;
		let Caller::Player(user) = caller else {
			return Err(SupportError::Forbidden(
				"Support is only open to dashboard sessions"
			)
			.into_response());
		};
		if !has(bits, perm::ADMINISTRATOR) && bits & ANY == 0 {
			return Err(SupportError::Forbidden(
				"Authenticated player does not have permission"
			)
			.into_response());
		}
		Ok(Self(SupportStaff { user, bits }))
	}
}

pub(in crate::api) const READ_ANY: u64 =
	perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT | perm::SUPPORT_DEV;

pub(in crate::api) type ReadGate = StaffGate<READ_ANY>;
pub(in crate::api) type NoteGate =
	StaffGate<{ perm::MANAGE_SUPPORT | perm::SUPPORT_DEV }>;
pub(in crate::api) type ManageGate = StaffGate<{ perm::MANAGE_SUPPORT }>;
pub(in crate::api) type StatsGate =
	StaffGate<{ perm::VIEW_SUPPORT | perm::MANAGE_SUPPORT }>;
