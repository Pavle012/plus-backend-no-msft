use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "WITH stale AS (SELECT g.id, g.owner_id FROM groups g WHERE g.kind = 'group' \
                  AND ((g.owner_id IS NULL AND g.name IS NOT NULL) OR (g.owner_id IS NOT NULL \
                  AND (NOT EXISTS (SELECT 1 FROM group_members m WHERE m.group_id = g.id AND \
                  m.user_id = g.owner_id) OR EXISTS (SELECT 1 FROM \"user\" u WHERE u.id = \
                  g.owner_id AND u.blacklisted))))), moved AS (SELECT id, owner_id AS \
                  previous, group_owner_successor(id, owner_id) AS successor FROM stale), \
                  updated AS (UPDATE groups g SET owner_id = moved.successor FROM moved WHERE \
                  g.id = moved.id AND moved.successor IS NOT NULL RETURNING g.id, \
                  moved.previous, moved.successor) UPDATE group_members m SET role = CASE WHEN \
                  m.user_id = updated.successor THEN 'owner'::group_member_role ELSE \
                  'member'::group_member_role END FROM updated WHERE m.group_id = updated.id \
                  AND (m.user_id = updated.successor OR m.user_id = updated.previous)";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager.get_connection().execute_unprepared(UP).await?;
		Ok(())
	}

	async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> { Ok(()) }
}
