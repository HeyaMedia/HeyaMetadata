-- Copy the saved provider answers from the old schema. `heya-metadata reparse`
-- turns them into rows afterwards. It can be run again: known answers stay.

-- step: languages
INSERT INTO terms (family,code,name)
SELECT DISTINCT 'language',a.language,a.language FROM public.provider_answer a WHERE a.language<>'und'
  AND NOT EXISTS (SELECT 1 FROM terms t WHERE t.family='language' AND t.code=a.language);

-- step: providers
INSERT INTO providers (provider,interval_ms,slots) VALUES ('listenbrainz',1100,1),('trakt',1100,1) ON CONFLICT DO NOTHING;

-- step: sources
INSERT INTO sources (provider,section,key,language_id,state,checked_at,changed_at)
SELECT a.provider,a.kind,a.external,t.id,'ready',a.received,a.received
FROM public.provider_answer a LEFT JOIN terms t ON t.family='language' AND t.code=a.language
WHERE a.provider<>'musicbrainz' ORDER BY a.provider,a.kind,a.external
ON CONFLICT DO NOTHING;

-- step: answers
INSERT INTO answers (source_id,received_at,checksum,body)
SELECT s.id,a.received,a.checksum,a.body
FROM public.provider_answer a LEFT JOIN terms t ON t.family='language' AND t.code=a.language
JOIN sources s ON s.provider=a.provider AND s.section=a.kind AND s.key=a.external AND s.language_id IS NOT DISTINCT FROM t.id
ON CONFLICT DO NOTHING;

-- step: not copied (must be zero)
SELECT (SELECT count(*) FROM public.provider_answer WHERE provider<>'musicbrainz') - (SELECT count(*) FROM answers) AS missing,
    (SELECT count(*) FROM answers) AS answers;
