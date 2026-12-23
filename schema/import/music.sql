-- Fill the music tables from the old schema `mb`. Items keep their numbers.
-- Run it with `heya-metadata sql`. Every step commits, and it starts over by
-- itself: the first step empties what this file fills.

-- step: save the definitions of indexes and foreign keys
CREATE TABLE IF NOT EXISTS public.import_saved AS
SELECT 1 AS phase, c.conrelid::regclass::text AS tab, c.conname::text AS name,
       format('ALTER TABLE %s ADD CONSTRAINT %I %s', c.conrelid::regclass, c.conname, pg_get_constraintdef(c.oid)) AS make,
       format('ALTER TABLE %s DROP CONSTRAINT IF EXISTS %I', c.conrelid::regclass, c.conname) AS remove, c.contype::text AS type
FROM pg_constraint c WHERE c.connamespace='heya'::regnamespace AND c.contype IN ('f','u')
  AND c.conrelid IN (SELECT format('heya.%I',t)::regclass FROM unnest(ARRAY['items','external_ids','titles','descriptions','ratings','genres','item_genres','websites',
    'areas','artists','artist_credits','artist_credit_names','labels','places','events','instruments','works','work_attributes','albums','releases','songs',
    'discs','tracks','disc_ids','release_labels','release_countries','link_types','links','link_details','musicbrainz_records']) t)
UNION ALL
SELECT 0, i.indrelid::regclass::text, i.indexrelid::regclass::text, pg_get_indexdef(i.indexrelid),
       format('DROP INDEX IF EXISTS %s', i.indexrelid::regclass), 'i'
FROM pg_index i JOIN pg_class x ON x.oid=i.indexrelid
WHERE x.relnamespace='heya'::regnamespace AND x.relname LIKE 'idx\_%'
  AND i.indrelid IN (SELECT format('heya.%I',t)::regclass FROM unnest(ARRAY['items','titles','item_genres','websites','artists','labels','places',
    'artist_credit_names','albums','releases','songs','tracks','disc_ids','release_labels','release_countries','links']) t);

-- step: remove them for the load
DO $$ DECLARE r record; BEGIN
    FOR r IN SELECT remove FROM public.import_saved ORDER BY phase DESC LOOP EXECUTE r.remove; END LOOP;
END $$;

-- step: empty
TRUNCATE items, terms, genres, artist_credits, link_types CASCADE;

-- step: terms
INSERT INTO terms (id,family,code,name,musicbrainz_id)
SELECT id, (ARRAY['type','gender','release status','packaging','album type','other album type','format','country','iso language','script','quality','language','alias type','attribute','work attribute'])[family],
       CASE WHEN family=12 THEN replace(name,'_','-') ELSE coalesce(mbid::text,name) END, name, mbid
FROM mb.term;

-- step: items
INSERT INTO items (id,uuid,kind,title,sort_title,disambiguation,date,rating,votes)
SELECT i.id, i.mbid,
    (ARRAY['area','artist','event','instrument','label','place','song','release','album','series','work',NULL,'genre','mood'])[i.kind]::item_kind,
    i.title, i.sort_name, i.disambiguation, d.date, least(i.rating*2,10), i.votes
FROM mb.item i LEFT JOIN (
    SELECT id,begin_date AS date FROM mb.artist WHERE begin_date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,begin_date FROM mb.label WHERE begin_date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,begin_date FROM mb.area WHERE begin_date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,begin_date FROM mb.place WHERE begin_date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,begin_date FROM mb.event WHERE begin_date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,date FROM mb.recording WHERE date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,date FROM mb.release_group WHERE date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
    UNION ALL SELECT id,date FROM mb.release WHERE date ~ '^[0-9]{4}(-[0-9]{2}){0,2}$'
) d ON d.id=i.id;

-- step: musicbrainz_records
INSERT INTO musicbrainz_records (item_id,sequence,checksum)
SELECT i.id,i.sequence,h.hash FROM mb.item i LEFT JOIN mb.item_hash h ON h.item=i.id WHERE i.sequence IS NOT NULL;

-- step: musicbrainz_updates
INSERT INTO musicbrainz_updates (sequence,applied_at,snapshot,missing_kinds)
SELECT sequence,applied_at,snapshot,missing FROM mb.update ON CONFLICT DO NOTHING;

-- step: ratings
INSERT INTO ratings (item_id,provider,site,value,scale,votes)
SELECT id,'musicbrainz','musicbrainz',rating,5,votes FROM mb.item WHERE rating IS NOT NULL;

-- step: titles
INSERT INTO titles (item_id,language_id,position,is_primary,provider,type,title,sort_title,begin_date,end_date)
SELECT a.item,a.locale,a.ord,coalesce(a.is_primary,false),'musicbrainz',
    CASE lower(t.name) WHEN 'search hint' THEN 'search hint' WHEN 'legal name' THEN 'legal name' ELSE 'alias' END,
    a.name,a.sort_name,a.begin_date,a.end_date
FROM mb.alias a LEFT JOIN mb.term t ON t.id=a.type;

-- step: descriptions
INSERT INTO descriptions (item_id,provider,type,text) SELECT item,'musicbrainz','note',text FROM mb.note;

-- step: genres
INSERT INTO genres (id,type,name,note,musicbrainz_id)
SELECT g.id, CASE WHEN g.mbid IS NULL THEN 'tag' ELSE 'genre' END, g.name, nullif(g.note,''), g.mbid FROM mb.genre g;

-- step: item_genres
INSERT INTO item_genres (item_id,genre_id,votes,position,provider)
SELECT DISTINCT ON (item,genre) item,genre,votes,ord,'musicbrainz' FROM mb.item_genre ORDER BY item,genre,is_tag,ord;

-- step: areas
INSERT INTO areas (item_id,type_id,ended,end_date,iso_codes)
SELECT i.id,i.type,coalesce(a.ended,false),a.end_date,nullif(coalesce(a.iso1,'{}')||coalesce(a.iso2,'{}')||coalesce(a.iso3,'{}'),'{}')
FROM mb.item i LEFT JOIN mb.area a ON a.id=i.id WHERE i.kind=1;

-- step: artists
INSERT INTO artists (item_id,area_id,begin_area_id,end_area_id,type_id,gender_id,country_id,ended,end_date,latest_release,ipis,isnis)
SELECT i.id,a.area,a.begin_area,a.end_area,i.type,a.gender,i.country,coalesce(a.ended,false),a.end_date,nullif(r.latest,''),a.ipis,a.isnis
FROM mb.item i LEFT JOIN mb.artist a ON a.id=i.id LEFT JOIN mb.artist_rank r ON r.artist=i.id WHERE i.kind=2;

-- step: artist_credits
INSERT INTO artist_credits (id) SELECT id FROM mb.credit;

-- step: artist_credit_names
INSERT INTO artist_credit_names (artist_credit_id,artist_id,position,name,join_phrase)
SELECT credit,artist,position,name,join_phrase FROM mb.credit_artist;

-- step: labels
INSERT INTO labels (item_id,area_id,label_code,type_id,country_id,ended,end_date,ipis,isnis)
SELECT i.id,a.area,a.label_code,i.type,i.country,coalesce(a.ended,false),a.end_date,a.ipis,a.isnis FROM mb.item i LEFT JOIN mb.label a ON a.id=i.id WHERE i.kind=5;

-- step: places
INSERT INTO places (item_id,latitude,longitude,area_id,type_id,ended,end_date,address)
SELECT i.id,a.latitude,a.longitude,a.area,i.type,coalesce(a.ended,false),a.end_date,a.address FROM mb.item i LEFT JOIN mb.place a ON a.id=i.id WHERE i.kind=6;

-- step: events
INSERT INTO events (item_id,type_id,cancelled,end_date,start_time,setlist)
SELECT i.id,i.type,coalesce(a.cancelled,false),a.end_date,a.start_time,a.setlist FROM mb.item i LEFT JOIN mb.event a ON a.id=i.id WHERE i.kind=3;

-- step: instruments
INSERT INTO instruments (item_id,type_id) SELECT i.id,i.type FROM mb.item i WHERE i.kind=4;

-- step: instrument descriptions
INSERT INTO descriptions (item_id,provider,type,text) SELECT id,'musicbrainz','overview',description FROM mb.instrument WHERE description<>'';

-- step: works
INSERT INTO works (item_id,type_id,language_ids,iswcs)
SELECT i.id,i.type,coalesce(w.languages,CASE WHEN w.language IS NOT NULL THEN ARRAY[w.language] END),w.iswcs
FROM mb.item i LEFT JOIN mb.work w ON w.id=i.id WHERE i.kind=11;

-- step: work_attributes
INSERT INTO work_attributes (work_id,position,type_id,value_id,value) SELECT work,ord,type,value_id,value FROM mb.work_attribute;

-- step: albums
INSERT INTO albums (item_id,artist_credit_id,type_id,other_type_ids)
SELECT i.id,i.credit,g.primary_type,g.secondary_types FROM mb.item i LEFT JOIN mb.release_group g ON g.id=i.id WHERE i.kind=9;

-- step: releases
INSERT INTO releases (item_id,album_id,artist_credit_id,cover_count,status_id,packaging_id,quality_id,language_id,script_id,country_id,has_front,has_back,barcode,asin)
SELECT i.id,r.album_group,i.credit,coalesce(r.cover_count,0),r.status,r.packaging,r.quality,r.language,r.script,i.country,coalesce(r.cover_front,false),coalesce(r.cover_back,false),r.barcode,r.asin
FROM mb.item i LEFT JOIN mb.release r ON r.id=i.id WHERE i.kind=8;

-- step: songs
INSERT INTO songs (item_id,artist_credit_id,length_ms,is_video,isrcs)
SELECT i.id,i.credit,s.length,coalesce(s.video,false),s.isrcs FROM mb.item i LEFT JOIN mb.recording s ON s.id=i.id WHERE i.kind=7;

-- step: discs
INSERT INTO discs (release_id,track_count,position,format_id,uuid,title)
SELECT release,track_count,position,format,mbid,title FROM mb.medium ORDER BY release,position;

-- step: disc numbers index
CREATE UNIQUE INDEX import_discs ON discs (release_id,position);

-- step: tracks
INSERT INTO tracks (release_id,disc_id,song_id,artist_credit_id,length_ms,position,part,uuid,number,title)
SELECT t.release,d.id,t.recording,t.credit,t.length,t.position,t.part,t.mbid,t.number,t.title
FROM mb.track t JOIN discs d ON d.release_id=t.release AND d.position=t.medium;

-- step: disc_ids
INSERT INTO disc_ids (disc_id,code,sectors,offsets)
SELECT d.id,x.disc_id,x.sectors,x.offsets FROM mb.disc x JOIN discs d ON d.release_id=x.release AND d.position=x.medium_position
ON CONFLICT DO NOTHING;

-- step: disc numbers index done
DROP INDEX import_discs;

-- step: release_labels
INSERT INTO release_labels (release_id,label_id,position,catalog_number) SELECT release,label,ord,catalog_number FROM mb.release_label;

-- step: release_countries
INSERT INTO release_countries (release_id,area_id,position,date) SELECT release,area,ord,date FROM mb.release_event;

-- step: link_types
INSERT INTO link_types (id,from_kind,to_kind,musicbrainz_id,name)
SELECT id,(k.names)[kind0]::item_kind,(k.names)[kind1]::item_kind,mbid,name
FROM mb.link_type,(SELECT ARRAY['area','artist','event','instrument','label','place','song','release','album','series','work',NULL,'genre','mood'] AS names) k
WHERE 12 NOT IN (kind0,kind1);

-- step: links
INSERT INTO links (id,from_id,to_id,from_position,to_position,type_id)
SELECT l.id,l.a,l.b,l.ord_a,l.ord_b,l.type FROM mb.link l JOIN link_types t ON t.id=l.type;

-- step: link_details
INSERT INTO link_details (link_id,ordering,ended,begin_date,end_date,attribute_ids,value_ids,attribute_values,credited_ids,credited_names,from_name,to_name)
SELECT d.link,d.ordering_key,d.ended,d.begin_date,d.end_date,d.attributes,d.value_names,d.value_texts,d.credit_names,d.credit_texts,d.credit_a,d.credit_b
FROM mb.link_detail d JOIN mb.link l ON l.id=d.link JOIN link_types t ON t.id=l.type;

-- step: websites
INSERT INTO websites (item_id,ended,provider,type,url)
SELECT CASE WHEN y.kind1=12 THEN l.a ELSE l.b END, bool_and(coalesce(d.ended,false)),'musicbrainz',y.name,u.address
FROM mb.link l JOIN mb.link_type y ON y.id=l.type AND 12 IN (y.kind0,y.kind1)
JOIN mb.url u ON u.id=CASE WHEN y.kind1=12 THEN l.b ELSE l.a END
LEFT JOIN mb.link_detail d ON d.link=l.id
WHERE NOT (y.kind0=12 AND y.kind1=12) GROUP BY 1,4,5;

-- step: next numbers
SELECT setval(pg_get_serial_sequence('items','id'),greatest((SELECT max(id) FROM items),(SELECT last_value FROM mb.node))) AS items,
    setval(pg_get_serial_sequence('terms','id'),(SELECT max(id) FROM terms)) AS terms,
    setval(pg_get_serial_sequence('genres','id'),(SELECT max(id) FROM genres)) AS genres,
    setval(pg_get_serial_sequence('artist_credits','id'),(SELECT max(id) FROM artist_credits)) AS credits,
    setval(pg_get_serial_sequence('link_types','id'),(SELECT max(id) FROM link_types)) AS types,
    setval(pg_get_serial_sequence('links','id'),(SELECT max(id) FROM links)) AS links;
