use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &[&str] = &[
	"CREATE OR REPLACE FUNCTION group_owner_successor(target_group integer, leaving \
	 integer) RETURNS integer LANGUAGE sql STABLE AS $$ SELECT m.user_id FROM \
	 group_members m JOIN \"user\" u ON u.id = m.user_id WHERE m.group_id = target_group \
	 AND m.user_id IS DISTINCT FROM leaving AND NOT u.blacklisted ORDER BY m.joined_at, \
	 m.user_id LIMIT 1 $$",
	"CREATE OR REPLACE FUNCTION group_owner_left() RETURNS trigger LANGUAGE plpgsql AS $$ \
	 DECLARE successor integer; BEGIN IF EXISTS (SELECT 1 FROM groups g WHERE g.id = \
	 OLD.group_id AND g.kind = 'group' AND (g.owner_id = OLD.user_id OR (g.owner_id IS \
	 NULL AND g.name IS NOT NULL))) THEN successor := \
	 group_owner_successor(OLD.group_id, OLD.user_id); UPDATE groups SET owner_id = \
	 successor WHERE id = OLD.group_id; IF successor IS NOT NULL THEN UPDATE \
	 group_members SET role = 'owner' WHERE group_id = OLD.group_id AND user_id = \
	 successor; END IF; END IF; RETURN NULL; END $$",
	"CREATE TRIGGER group_owner_left AFTER DELETE ON group_members FOR EACH ROW EXECUTE \
	 FUNCTION group_owner_left()",
	"CREATE OR REPLACE FUNCTION group_owner_banned() RETURNS trigger LANGUAGE plpgsql AS \
	 $$ DECLARE owned record; successor integer; BEGIN FOR owned IN SELECT id FROM groups \
	 WHERE owner_id = NEW.id AND kind = 'group' LOOP successor := \
	 group_owner_successor(owned.id, NEW.id); IF successor IS NOT NULL THEN UPDATE groups \
	 SET owner_id = successor WHERE id = owned.id; UPDATE group_members SET role = CASE \
	 WHEN user_id = successor THEN 'owner'::group_member_role ELSE \
	 'member'::group_member_role END WHERE group_id = owned.id AND user_id IN (successor, \
	 NEW.id); END IF; END LOOP; RETURN NULL; END $$",
	"CREATE TRIGGER group_owner_banned AFTER UPDATE OF blacklisted ON \"user\" FOR EACH \
	 ROW WHEN (NEW.blacklisted AND NOT OLD.blacklisted) EXECUTE FUNCTION \
	 group_owner_banned()"
];

const DOWN: &[&str] = &[
	"DROP TRIGGER IF EXISTS group_owner_banned ON \"user\"",
	"DROP FUNCTION IF EXISTS group_owner_banned()",
	"DROP TRIGGER IF EXISTS group_owner_left ON group_members",
	"DROP FUNCTION IF EXISTS group_owner_left()",
	"DROP FUNCTION IF EXISTS group_owner_successor(integer, integer)"
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in UP {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		let db = manager.get_connection();
		for statement in DOWN {
			db.execute_unprepared(statement).await?;
		}
		Ok(())
	}
}
