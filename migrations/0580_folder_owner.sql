-- A team can own a folder. Ownership says who looks after it, grants still say who may use it.
ALTER TABLE folder ADD COLUMN owner_team_id BIGINT;
ALTER TABLE folder ADD CONSTRAINT folder_owner_team
    FOREIGN KEY (org_id, owner_team_id) REFERENCES team (org_id, id) ON DELETE SET NULL (owner_team_id);
CREATE INDEX folder_owner_team_id ON folder (org_id, owner_team_id) WHERE owner_team_id IS NOT NULL;
