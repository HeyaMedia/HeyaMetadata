-- Each service has its own database, including its own River queue.
CREATE TABLE service_identity (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    service text NOT NULL,
    hybrid boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now()
);

INSERT INTO service_identity (service) VALUES ('heya-metadata');

CREATE TABLE api_client (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name text NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 80),
    token_hash bytea NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- A deployment is one sharing scope. Client tokens do not become part of the shared key.
CREATE TABLE entity (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    kind text NOT NULL,
    redirect uuid REFERENCES entity,
    retired boolean NOT NULL DEFAULT false,
    CHECK (id <> redirect),
    UNIQUE (id,kind)
);
CREATE TABLE claim (
    kind text NOT NULL,
    scheme text NOT NULL,
    value text NOT NULL,
    entity_id uuid NOT NULL,
    PRIMARY KEY (kind,scheme,value),
    FOREIGN KEY (entity_id,kind) REFERENCES entity(id,kind),
    UNIQUE (entity_id,scheme)
);
CREATE TABLE projection (
    entity_id uuid NOT NULL REFERENCES entity,
    language text NOT NULL,
    revision bigint NOT NULL CHECK (revision>0),
    body jsonb NOT NULL,
    links jsonb NOT NULL,
    localized jsonb NOT NULL DEFAULT '{}'::jsonb,
    names text[] NOT NULL,
    PRIMARY KEY (entity_id,language)
);
CREATE INDEX projection_names ON projection USING gin(names);
CREATE TABLE stream (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    head bigint NOT NULL DEFAULT 0,
    floor bigint NOT NULL DEFAULT 0 CHECK(floor BETWEEN 0 AND head)
);
INSERT INTO stream DEFAULT VALUES;
-- Allocate only under the stream lock so a later cursor cannot commit first.
CREATE TABLE catalog_change (
    seq bigint PRIMARY KEY,
    entity_id uuid NOT NULL REFERENCES entity,
    language text NOT NULL,
    revision bigint NOT NULL,
    action text NOT NULL,
    target uuid REFERENCES entity,
    published_at timestamptz NOT NULL DEFAULT now()
);

-- Rate and concurrency budgets are shared by every caller and worker.
CREATE TABLE provider_gate (
    provider text PRIMARY KEY,
    paused boolean NOT NULL DEFAULT false,
    next_start timestamptz NOT NULL DEFAULT now(),
    interval_ms integer NOT NULL CHECK (interval_ms > 0),
    slots integer NOT NULL CHECK (slots > 0),
    blocked_until timestamptz
);

INSERT INTO provider_gate (provider, interval_ms, slots) VALUES
    ('acoustid', 1100, 1),
    ('anidb', 5000, 1),
    ('anilist', 2500, 1),
    ('anime_lists', 1000, 1),
    ('apple', 3200, 1),
    ('coverart', 1100, 1),
    ('deezer', 1100, 1),
    ('discogs', 1400, 1),
    ('fanart', 1000, 1),
    ('kitsu', 1200, 1),
    ('lastfm', 1100, 1),
    ('lrclib', 1100, 1),
    ('mal', 1500, 1),
    ('musicbrainz', 1100, 1),
    ('omdb', 1000, 1),
    ('openopus', 1500, 1),
    ('spotify', 1200, 1),
    ('thexem', 2000, 1),
    ('tidal', 1200, 1),
    ('tmdb', 500, 2),
    ('tvdb', 1000, 1),
    ('tvmaze', 600, 1),
    ('wikidata', 1200, 1),
    ('youtube', 400, 1);

-- A successful document survives later failures. River retention never
-- resets the attempt budget. Only the worker updates the lease.
CREATE TABLE source_record (
    provider text NOT NULL REFERENCES provider_gate,
    kind text NOT NULL,
    external text NOT NULL,
    language text NOT NULL,
    entity_id uuid REFERENCES entity,
    generation uuid NOT NULL UNIQUE,
    requested_by uuid NOT NULL,
    state text NOT NULL CHECK (state IN ('queued','running','ready','missing','failed')),
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 3),
    deadline timestamptz NOT NULL,
    lease_until timestamptz,
    deferred boolean NOT NULL DEFAULT false,
    continuation text,
    CONSTRAINT valid_continuation CHECK (
    continuation IS NULL OR (provider='coverart' AND length(continuation)<=512) OR
    (provider='youtube' AND kind='track_video' AND
     continuation ~ '^[A-Za-z0-9_-]{11}(,[A-Za-z0-9_-]{11}){0,7}$') OR
    (provider='tvmaze' AND kind IN ('tv','anime') AND
     external ~ '^(tvdb:[1-9][0-9]{0,18}|imdb:tt[0-9]{7,12})$' AND
     continuation ~ '^[1-9][0-9]{0,18}$')
),
    error_code text,
    checked_at timestamptz,
    fresh_until timestamptz,
    revision bigint NOT NULL DEFAULT 0,
    adapter integer NOT NULL DEFAULT 1,
    document jsonb,
    facts jsonb,
    digest bytea,
    -- A verified pointer replaces the full normalized observation. The
    -- published API document and fields used by local SQL remain available.
    archive_id uuid,
    archive_sha bytea,
    CHECK ((archive_id IS NULL) = (archive_sha IS NULL)),
    CHECK (archive_id IS NULL OR (entity_id IS NOT NULL AND document IS NOT NULL AND octet_length(archive_sha)=32)),
    PRIMARY KEY (provider,kind,external,language),
    CHECK ((document IS NULL) = (revision = 0)),
    CHECK (state <> 'ready' OR document IS NOT NULL),
    CHECK (state NOT IN ('ready','missing') OR fresh_until IS NOT NULL),
    CHECK ((state = 'running') = (lease_until IS NOT NULL))
);
CREATE INDEX source_entity ON source_record(entity_id);
CREATE INDEX source_outstanding ON source_record(requested_by) WHERE state IN ('queued','running');
CREATE INDEX source_busy ON source_record(provider,lease_until) WHERE state='running';
CREATE INDEX deferred_sources ON source_record(provider,deadline) WHERE state='queued' AND deferred;
CREATE INDEX failed_generations ON source_record(deadline,generation) WHERE state='failed';

CREATE TABLE receipt (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    client_id uuid NOT NULL REFERENCES api_client ON DELETE CASCADE,
    generation uuid NOT NULL REFERENCES source_record(generation) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (generation, client_id)
);

CREATE TABLE imported_source (
    entity_id uuid NOT NULL REFERENCES entity,
    provider text NOT NULL,
    external text NOT NULL DEFAULT 'extract',
    facts jsonb NOT NULL,
    revision bigint NOT NULL DEFAULT 1,
    imported_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (entity_id,provider,external)
);

CREATE TABLE candidate (
    token uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    actor uuid NOT NULL,
    generation uuid NOT NULL REFERENCES source_record(generation) ON DELETE CASCADE,
    position integer NOT NULL CHECK (position BETWEEN 0 AND 19),
    expires timestamptz NOT NULL,
    UNIQUE (actor,generation,position)
);
CREATE INDEX candidate_expiry ON candidate(expires);
CREATE INDEX candidate_generation ON candidate(generation);

CREATE TABLE identity_decision (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    action text NOT NULL CHECK (action IN ('merge','reject','retire')),
    original uuid NOT NULL REFERENCES entity,
    target uuid REFERENCES entity,
    actor text NOT NULL CHECK (length(actor) BETWEEN 1 AND 100),
    reason text NOT NULL CHECK (length(reason) BETWEEN 1 AND 500),
    decided_at timestamptz NOT NULL DEFAULT now()
);
-- References only. A link can resolve without scheduling a detail request.
CREATE TABLE dependency (
    source uuid NOT NULL REFERENCES entity,
    target uuid NOT NULL REFERENCES entity,
    PRIMARY KEY (target,source)
);
CREATE INDEX dependency_source ON dependency(source);
CREATE INDEX claim_value ON claim(lower(value));
CREATE INDEX catalog_title ON projection(lower((body->>'title')));

-- Find only one show's typed children, including episodes published before
-- the provider's season list. Keep TV and anime ID namespaces independent.
CREATE INDEX claim_series_order ON claim (split_part(value, '/', 1), kind)
    WHERE scheme = 'tmdb_order';

-- Short-lived input only. Exclude this table's data from logical backups.
-- An unclean PostgreSQL restart can lose pending inputs and fails them closed.
CREATE UNLOGGED TABLE fingerprint_input (
    generation uuid PRIMARY KEY REFERENCES source_record(generation) ON DELETE CASCADE,
    expires timestamptz NOT NULL,
    duration integer NOT NULL CHECK(duration BETWEEN 1 AND 86400),
    fingerprint text NOT NULL CHECK(octet_length(fingerprint) BETWEEN 16 AND 65536)
);
CREATE INDEX fingerprint_expiry ON fingerprint_input(expires);

-- Append-only decisions. A NULL bucket restores automatic grouping for
-- this member. A bucket has meaning only within its artist's discography.
CREATE TABLE discography_decision (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    artist uuid NOT NULL REFERENCES entity,
    member uuid NOT NULL REFERENCES entity,
    bucket uuid,
    action text NOT NULL CHECK (action IN ('join','separate','reset')),
    actor text NOT NULL CHECK (length(trim(actor)) BETWEEN 1 AND 100),
    reason text NOT NULL CHECK (length(trim(reason)) BETWEEN 1 AND 500),
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((action='reset') = (bucket IS NULL))
);
CREATE INDEX discography_review_latest ON discography_decision (artist,member,seq DESC);

CREATE INDEX source_for_archive ON source_record(checked_at,generation)
    WHERE archive_id IS NULL AND entity_id IS NOT NULL AND digest IS NOT NULL AND state='ready';
CREATE UNIQUE INDEX archived_source_id ON source_record(archive_id) WHERE archive_id IS NOT NULL;

-- Exact title lookup stays local. A failed daily download keeps the last good set.
CREATE TABLE anidb_title_sync (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    attempted_at timestamptz,
    updated_at timestamptz,
    titles integer NOT NULL DEFAULT 0
);
INSERT INTO anidb_title_sync DEFAULT VALUES;

CREATE TABLE anidb_title (
    aid bigint NOT NULL CHECK (aid > 0),
    title text NOT NULL,
    language text NOT NULL,
    category text NOT NULL,
    normalized text NOT NULL
);
CREATE INDEX anidb_title_lookup ON anidb_title(normalized, aid);
CREATE INDEX anidb_title_entry ON anidb_title(aid);
CREATE INDEX mapped_season_series ON claim (split_part(value, '/', 1))
    WHERE kind='anime_season' AND scheme='thexem_order';

-- Each installation advances its own completion cursor under a row lock.
-- Completed rows double as the event log. No public cursor gaps reveal other clients.
CREATE TABLE completion_stream (
    client_id uuid PRIMARY KEY REFERENCES api_client ON DELETE CASCADE,
    id uuid NOT NULL DEFAULT gen_random_uuid(),
    head bigint NOT NULL DEFAULT 0,
    floor bigint NOT NULL DEFAULT 0 CHECK (floor BETWEEN 0 AND head)
);
CREATE TABLE lookup_request (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    client_id uuid NOT NULL REFERENCES api_client ON DELETE CASCADE,
    intent uuid NOT NULL,
    digest bytea NOT NULL,
    kind text NOT NULL,
    language text NOT NULL,
    ids jsonb NOT NULL,
    sections text[] NOT NULL,
    generation uuid,
    outcome jsonb,
    seq bigint,
    finished_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (client_id,intent),
    UNIQUE (client_id,seq),
    CHECK ((outcome IS NULL) = (finished_at IS NULL)),
    CHECK (seq IS NULL OR outcome IS NOT NULL)
);
CREATE INDEX lookup_wait ON lookup_request(generation) WHERE outcome IS NULL;
CREATE INDEX lookup_pending ON lookup_request(client_id,created_at) WHERE outcome IS NULL;
CREATE INDEX lookup_retention ON lookup_request(finished_at) WHERE finished_at IS NOT NULL;

-- Only an explicit lookup can propose these sections. Supplied evidence never
-- becomes an entity claim. Waiting for prerequisites costs no River jobs.
CREATE TABLE lookup_extra (
    entity_id uuid NOT NULL REFERENCES entity,
    language text NOT NULL,
    section text NOT NULL,
    client_id uuid NOT NULL REFERENCES api_client ON DELETE CASCADE,
    deadline timestamptz NOT NULL DEFAULT now()+interval '60 minutes',
    due timestamptz DEFAULT now(),
    generation uuid,
    mbid uuid,
    PRIMARY KEY (entity_id,language,section)
);
CREATE INDEX lookup_extra_due ON lookup_extra(due) WHERE due IS NOT NULL;
CREATE INDEX lookup_extra_wait ON lookup_extra(generation) WHERE generation IS NOT NULL;
CREATE INDEX lookup_extra_expiry ON lookup_extra(deadline);

CREATE TABLE provider_budget (
    provider text PRIMARY KEY REFERENCES provider_gate,
    period text NOT NULL CHECK(period IN ('rolling_day','utc_month')),
    allowance integer NOT NULL CHECK(allowance>0)
);
INSERT INTO provider_budget VALUES ('omdb','rolling_day',1000),('lastfm','utc_month',50000),('youtube','rolling_day',90);

-- No credentials, names, client IDs or queries. Rolling windows keep individual
-- starts, while a monthly allowance uses one counter for the entire month.
CREATE TABLE provider_charge (
    provider text NOT NULL REFERENCES provider_budget,
    bucket timestamptz NOT NULL,
    starts integer NOT NULL DEFAULT 1 CHECK(starts>0),
    PRIMARY KEY(provider,bucket)
);

CREATE VIEW provider_usage AS
SELECT b.provider,b.period,b.allowance,coalesce(sum(c.starts),0)::bigint AS used,
       greatest(0,b.allowance-coalesce(sum(c.starts),0))::bigint AS remaining,
       CASE b.period WHEN 'utc_month' THEN
           (date_trunc('month',now() AT TIME ZONE 'UTC')+interval '1 month') AT TIME ZONE 'UTC'
           ELSE min(c.bucket)+interval '24 hours' END AS next_credit
FROM provider_budget b LEFT JOIN provider_charge c ON c.provider=b.provider
   AND CASE b.period WHEN 'rolling_day' THEN c.bucket>now()-interval '24 hours'
       ELSE c.bucket=date_trunc('month',now(),'UTC') END
GROUP BY b.provider;
CREATE INDEX receipt_retention ON receipt(created_at);
CREATE INDEX private_search_retention ON source_record(deadline,generation)
    WHERE (starts_with(kind,'search_') OR kind='artist_url') AND state IN ('ready','missing','failed');

-- Search as you type. Trigrams match partial words, small typos and any script
-- in the saved names (lowercased titles, aliases and their name keys).
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE FUNCTION search_text(names text[]) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN array_to_string(names, ' ');
CREATE INDEX projection_search ON projection USING gin (search_text(names) gin_trgm_ops);

CREATE FUNCTION catalog_translations(owner_id uuid, preferred text)
RETURNS jsonb LANGUAGE sql STABLE AS $$
WITH docs AS MATERIALIZED (
    SELECT provider,language,external,coalesce(facts,document) AS f
    FROM source_record
    WHERE entity_id=owner_id AND document IS NOT NULL AND
        (provider IN ('tmdb','tvdb','lastfm','discogs','tvmaze') OR
         (provider='musicbrainz' AND external NOT LIKE '%/%'))
), offers AS (
    SELECT replace(t.key,'_','-') AS tag,field.name,d.provider,d.language,d.external,
           t.value AS value,field.priority
    FROM docs d
    CROSS JOIN LATERAL (VALUES
        ('title',d.f->'titles',1),
        ('overview',d.f->'descriptions',1),
        ('title',jsonb_build_object(d.language,d.f->>'title'),0),
        ('title',jsonb_build_object(coalesce(d.f#>>'{detail,data,original_language}','und'),
                                     d.f->>'original_title'),2)
    ) AS field(name,labels,priority)
    CROSS JOIN LATERAL jsonb_each_text(field.labels) t
    WHERE t.key <> 'und' AND t.key ~ '^[A-Za-z]{2,3}([_-][A-Za-z]{2,4}){0,2}$'
        AND btrim(t.value) <> ''
), chosen AS (
    SELECT DISTINCT ON (tag,name) tag,name,value,provider
    FROM offers
    ORDER BY tag,name,(language=preferred) DESC,priority,
        CASE provider WHEN 'tmdb' THEN 0 WHEN 'musicbrainz' THEN 0 ELSE 1 END,
        provider,language,external,value
), variants AS (
    SELECT tag,jsonb_object_agg(name,jsonb_build_object('value',value,'source',provider)) AS fields
    FROM chosen GROUP BY tag
)
SELECT coalesce(jsonb_object_agg(tag,fields),'{}'::jsonb) FROM variants
$$;

-- An exact locale outranks a bare language and then another region.
-- A script-specific spelling cannot silently replace a different script.
CREATE FUNCTION catalog_text(variants jsonb, requested text, field_name text)
RETURNS jsonb LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
SELECT coalesce(
    (variants->requested->field_name) || jsonb_build_object('language',requested),
    (variants->split_part(requested,'-',1)->field_name)
        || jsonb_build_object('language',split_part(requested,'-',1)),
    (SELECT item.value->field_name || jsonb_build_object('language',item.key)
     FROM jsonb_each(variants) AS item
     WHERE item.value ? field_name AND split_part(item.key,'-',1)=split_part(requested,'-',1)
       AND CASE WHEN requested LIKE 'zh-%' THEN
            CASE WHEN requested IN ('zh-TW','zh-HK') THEN item.key IN ('zh-TW','zh-HK','zh-Hant','zh-Hant-TW','zh-Hant-HK')
                 ELSE item.key IN ('zh-CN','zh-SG','zh-Hans','zh-Hans-CN','zh-Hans-SG') END
           ELSE item.key ~ '^[a-z]{2,3}-[A-Z]{2}$' END
     ORDER BY (item.key='en-US') DESC,item.key LIMIT 1))
$$;

-- Studios and networks live inside records as links, not as records. Index
-- their names for search, and the links themselves so a studio or network
-- page can list every record that credits it.
CREATE FUNCTION company_text(links jsonb) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
    RETURN (SELECT string_agg(lower(l->>'title'), ' ') FROM jsonb_array_elements(links) l
            WHERE l->>'relation' IN ('studio', 'network'));
CREATE INDEX projection_companies ON projection USING gin (company_text(links) gin_trgm_ops);
CREATE INDEX projection_links ON projection USING gin (links jsonb_path_ops);

-- Temporary signed CDN URLs stay separate from durable source documents.
-- Exclude this table's data from logical backups, like fingerprint_input.
CREATE UNLOGGED TABLE deezer_preview (
    generation uuid PRIMARY KEY REFERENCES source_record(generation)
        ON DELETE CASCADE ON UPDATE CASCADE,
    clips jsonb NOT NULL
);
CREATE INDEX deezer_preview_cleanup ON source_record (deadline)
    WHERE provider='deezer' AND kind='album_preview';

CREATE INDEX track_video_cleanup ON source_record(deadline)
    WHERE provider='youtube' AND kind='track_video';

-- Store the next wall-clock slot, not a per-process timer. No provider work
-- is enabled by installing the scheduler.
CREATE TABLE task_schedule (
    name text PRIMARY KEY,
    expression text NOT NULL,
    next_run timestamptz,
    CHECK (name IN ('cleanup','refresh','anidb_titles','musicbrainz_sync',
                    'musicbrainz_snapshot','clickhouse_flush'))
);
INSERT INTO task_schedule(name,expression,next_run) VALUES
    ('cleanup','17 * * * *',now()),
    ('refresh','*/15 * * * *',NULL),
    ('anidb_titles','10 * * * *',NULL),
    ('musicbrainz_sync','25 * * * *',NULL),
    ('musicbrainz_snapshot','40 2 * * 0',NULL),
    ('clickhouse_flush','*/5 * * * *',NULL);

-- Keep a compact operational history independently of River's job retention.
CREATE TABLE task_run (
    job_id bigint PRIMARY KEY,
    name text NOT NULL REFERENCES task_schedule,
    queued_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz,
    finished_at timestamptz,
    outcome text CHECK (outcome IN ('completed','failed','cancelled','interrupted')),
    affected bigint
);
CREATE INDEX task_history ON task_run(name,job_id DESC);
CREATE INDEX task_active ON task_run(name) WHERE finished_at IS NULL;
CREATE INDEX refresh_candidates ON source_record(fresh_until)
    WHERE state='ready' AND entity_id IS NOT NULL;

-- Opt-in, bounded hand-off of accepted provider documents. Payloads are
-- removed as soon as ClickHouse acknowledges them.
CREATE TABLE archive_pending (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    provider text NOT NULL,
    kind text NOT NULL,
    external text NOT NULL,
    language text NOT NULL,
    entity_id uuid NOT NULL,
    observed timestamptz NOT NULL DEFAULT now(),
    representation text NOT NULL,
    body text NOT NULL
);

-- Local SQL builds translation indexes and freshness summaries without a
-- round-trip to the evidence store. The legacy movie response stays local.
CREATE FUNCTION source_summary(f jsonb, origin text, media text)
RETURNS jsonb LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT jsonb_strip_nulls(jsonb_build_object(
        'title',f->'title','date',f->'date','ids',f->'ids',
        'original_title',f->'original_title','titles',f->'titles',
        'descriptions',f->'descriptions',
        'watch', CASE WHEN f ? 'watch' THEN '{}'::jsonb END,
        'detail', CASE WHEN media='recording' AND origin='musicbrainz' THEN f->'detail'
          WHEN f#>>'{detail,data,original_language}' IS NOT NULL THEN
              jsonb_build_object('data',jsonb_build_object('original_language',f#>>'{detail,data,original_language}')) END,
        'links', CASE WHEN media='recording' AND origin='musicbrainz' THEN (
            SELECT jsonb_agg(l) FROM jsonb_array_elements(f->'links') l
                WHERE l->>'relation' IN ('artist_credit','release')) END))
$$;
