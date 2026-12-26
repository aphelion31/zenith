-- Which import brought a rule, so a later one replaces only its own and not a rule of a like name.
ALTER TABLE inhibition_rule ADD COLUMN imported_from TEXT;
