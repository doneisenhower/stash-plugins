-- recs: initial schema. See DESIGN.md section 6.

-- A small mirror of Stash scene metadata and activity. Stash stays the source of truth.
CREATE TABLE scene (
  id             integer PRIMARY KEY,          -- Stash scene ID
  title          text,
  date           text,
  duration       real,                         -- primary file; NULL means no file
  height         integer,
  studio_id      integer,
  created_at     timestamptz NOT NULL,
  updated_at     timestamptz NOT NULL,
  rating100      smallint,
  o_counter      integer NOT NULL DEFAULT 0,
  play_count     integer NOT NULL DEFAULT 0,
  play_duration  real    NOT NULL DEFAULT 0,
  resume_time    real    NOT NULL DEFAULT 0,
  last_played_at timestamptz,
  play_history   timestamptz[] NOT NULL DEFAULT '{}',
  o_history      timestamptz[] NOT NULL DEFAULT '{}'
);

-- kind: tag | performer | studio
CREATE TABLE feature (
  kind text    NOT NULL CHECK (kind IN ('tag', 'performer', 'studio')),
  id   integer NOT NULL,                       -- Stash ID within that kind
  name text    NOT NULL,
  PRIMARY KEY (kind, id)
);

CREATE TABLE scene_feature (
  scene_id   integer NOT NULL REFERENCES scene ON DELETE CASCADE,
  kind       text    NOT NULL,
  feature_id integer NOT NULL,
  PRIMARY KEY (scene_id, kind, feature_id),
  FOREIGN KEY (kind, feature_id) REFERENCES feature
);
CREATE INDEX ON scene_feature (kind, feature_id);

CREATE TABLE queue (
  id             uuid PRIMARY KEY,
  surface        text NOT NULL,                -- home | related | continue | because | again
  seed_scene_id  integer,
  ranker_version text NOT NULL,
  params         jsonb NOT NULL DEFAULT '{}',  -- includes now and RNG seed, for replay
  created_at     timestamptz NOT NULL DEFAULT now()
);

-- One row per recommended scene. This is also the impression log.
-- scene_id has no foreign key on purpose: history outlives deleted scenes.
CREATE TABLE queue_item (
  queue_id   uuid    NOT NULL REFERENCES queue ON DELETE CASCADE,
  position   integer NOT NULL,
  scene_id   integer NOT NULL,
  score      real    NOT NULL,
  is_explore boolean NOT NULL DEFAULT false,
  reasons    jsonb   NOT NULL DEFAULT '[]',
  seen_at    timestamptz,                      -- actually visible on screen
  clicked_at timestamptz,
  PRIMARY KEY (queue_id, position),
  UNIQUE (queue_id, scene_id)
);
CREATE INDEX ON queue_item (scene_id, seen_at);

-- No foreign key: a dislike outlives the scene.
CREATE TABLE feedback (
  scene_id   integer PRIMARY KEY,
  value      smallint NOT NULL CHECK (value IN (-1, 1)),
  created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE sync_state (
  job              text PRIMARY KEY,           -- full | metadata | activity
  last_ok_at       timestamptz,                -- start time of the last successful run
  last_started_at  timestamptz,
  last_duration_ms bigint,
  last_stats       jsonb,
  last_error       text
);
