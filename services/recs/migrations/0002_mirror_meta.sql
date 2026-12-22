-- Which Stash this mirror was built from. A sync against any other Stash is refused,
-- so two libraries can never be mixed in one mirror.
CREATE TABLE mirror_meta (
  key   text PRIMARY KEY,
  value text NOT NULL
);
