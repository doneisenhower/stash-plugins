-- "Less of this": a studio, performer or tag pushed down everywhere. Keyed by name,
-- like everything shown to the user, so it also covers features left out of the matrix.
CREATE TABLE less_of (
  kind       text NOT NULL CHECK (kind IN ('studio', 'performer', 'tag')),
  name       text NOT NULL,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (kind, name)
);
