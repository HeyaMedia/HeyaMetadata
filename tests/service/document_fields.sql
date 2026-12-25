-- One record of each kind with every part that a document can hold. Invented.
INSERT INTO terms(id,family,code,name) VALUES
  (30001,'test status','released','Released'),(30002,'test format','series','Series'),
  (30003,'test language','qaa','qaa'),(30004,'test country','QQ','Quiet Coast'),
  (30005,'job','actor','Actor'),(30006,'job','director','Director'),
  (30007,'test type','person','Person'),(30008,'test type','album','Album'),
  (30009,'test type','official','Official'),(30010,'test gender','female','Female'),
  (30011,'test department','acting','Acting'),(30012,'test episode type','standard','standard'),
  (30013,'test medium','cd','CD'),(30014,'test language','en','en')
ON CONFLICT(family,code) DO NOTHING;

INSERT INTO items(id,uuid,kind,title,date,popularity,votes,disambiguation)
SELECT n,('00000000-0000-4000-8000-00000000'||n)::uuid,k::item_kind,t,d,5,100,
       CASE WHEN k IN ('artist','album','release','song') THEN 'note' END
FROM (VALUES
  (1001,'artist','Someone','1990'),(1002,'artist','Another','1991'),
  (1003,'album','Tide','2001-02-03'),(1004,'release','Tide','2001-02-03'),
  (1005,'song','Anchor','2001-02-03'),
  (1010,'movie','Film','2002-03-04'),(1011,'collection','Set',NULL),
  (1020,'show','Series','2003-01-01'),(1021,'season','Season 1','2003-01-01'),
  (1022,'episode','Ebb','2003-01-01'),(1023,'episode','Flood','2999-01-01'),
  (1030,'show','Drawn','2004-01-01'),(1031,'season','Season 1','2004-01-01'),
  (1032,'episode','Line','2004-01-01'),
  (1040,'person','Ann','1970-01-01'),(1041,'company','Studio',NULL),
  (1042,'label','Imprint',NULL),(1043,'area','Coast',NULL)
) v(n,k,t,d);
INSERT INTO musicbrainz_records(item_id,sequence) VALUES(1001,1),(1002,1),(1003,1),(1004,1),(1005,1);

INSERT INTO titles(item_id,language_id,provider,type,title)
SELECT id,30003,'tmdb','alias','Also '||title FROM items;
INSERT INTO descriptions(item_id,language_id,provider,type,text)
SELECT id,30014,'tmdb',t,'About '||title FROM items,
  unnest(ARRAY['overview','tagline','biography','note']) t;
INSERT INTO ratings(item_id,votes,value,scale,provider,site) SELECT id,10,7,10,'tmdb','TMDB' FROM items;
INSERT INTO artwork(item_id,width,height,likes,language_id,provider,type,url,thumbnail_url)
SELECT id,100,150,3,30014,'tmdb',t,'https://img.test/'||id||'/'||t,'https://img.test/'||id||'/s'||t
FROM items, unnest(ARRAY['poster','backdrop']) t;
UPDATE items i SET image_id=(SELECT min(a.id) FROM artwork a WHERE a.item_id=i.id);
INSERT INTO genres(id,type,name) VALUES(30001,'genre','Calm'),(30002,'keyword','sea');
INSERT INTO item_genres(item_id,genre_id,provider) SELECT id,g,'tmdb' FROM items,
  unnest(ARRAY[30001,30002]) g;
INSERT INTO websites(item_id,provider,type,url)
SELECT id,'musicbrainz',t,u||id FROM items,
  (VALUES('home page','https://home.test/'),
         ('streaming','https://music.apple.com/us/artist/'),
         ('free streaming','https://www.deezer.com/artist/')) w(t,u);
INSERT INTO videos(item_id,language_id,provider,site,key,type,title)
SELECT id,30014,'tmdb','YouTube','k'||id,'Trailer','Trailer' FROM items;
INSERT INTO external_ids(item_id,kind,provider,value)
SELECT id,kind,p,id::text FROM items, unnest(ARRAY['tmdb','imdb','tvmaze','wikidata']) p;

INSERT INTO companies(item_id,country_id) VALUES(1041,30004);
INSERT INTO external_ids(item_id,kind,provider,value) VALUES(1041,'company','tmdb_watch','8');
INSERT INTO item_companies(item_id,company_id,role,provider)
SELECT t,1041,r,'tmdb' FROM unnest(ARRAY[1010,1020,1030]) t, unnest(ARRAY['studio','network']) r;
INSERT INTO country_releases(item_id,country_id,format_id,provider,date,certification)
SELECT t,30004,30013,'tmdb','2002-03-04','PG' FROM unnest(ARRAY[1004,1010,1020,1030]) t;
INSERT INTO watch_offers(item_id,company_id,country_id,type,provider,url)
SELECT t,1041,30004,'subscription','tmdb','https://watch.test/'||t FROM unnest(ARRAY[1010,1020,1030]) t;

INSERT INTO movies(item_id,runtime_minutes,budget,revenue,status_id,language_id,country_ids,language_ids)
VALUES(1010,100,1000,2000,30001,30003,'{30004}','{30003}');
INSERT INTO relations(item_id,other_id,position,score,provider,type) VALUES
  (1011,1010,1,NULL,'tmdb','member'),(1010,1020,1,0.5,'tmdb','recommendation'),
  (1010,1020,1,0.5,'tmdb','similar'),(1001,1002,1,0.5,'listenbrainz','similar'),
  (1001,1005,1,NULL,'deezer','top_track'),(1020,1030,1,0.5,'tmdb','recommendation');
INSERT INTO shows(item_id,season_count,episode_count,runtime_minutes,status_id,format_id,language_id,
  anime,in_production,last_date,air_days,air_time,timezone,web_channel,channel_country,country_ids,language_ids)
SELECT t,1,2,25,30001,30002,30003,t=1030,true,'2003-01-01','{Sunday}','19:00','Asia/Tokyo','Stream','JP',
  '{30004}','{30003}' FROM unnest(ARRAY[1020,1030]) t;
INSERT INTO seasons(item_id,show_id,number,episode_count) VALUES(1021,1020,1,2),(1031,1030,1,1);
INSERT INTO episodes(item_id,season_id,number,absolute_number,runtime_minutes,type_id,production_code)
VALUES(1022,1021,1,1,25,30012,'P1'),(1023,1021,2,2,25,30012,'P2'),(1032,1031,1,1,25,30012,'P3');
INSERT INTO episode_numbers(episode_id,season,provider,ordering,number)
VALUES(1022,1,'tvdb','official','1'),(1032,1,'anime_lists','anidb','1');

INSERT INTO people(item_id,gender_id,department_id,died,birth_place)
VALUES(1040,30010,30011,'2020-01-01','Coast');
INSERT INTO credits(item_id,person_id,position,episode_count,job_id,provider,character)
SELECT t,1040,1,1,j,'tmdb',CASE j WHEN 30005 THEN 'Mira' END
FROM unnest(ARRAY[1010,1020,1022,1030,1032]) t, unnest(ARRAY[30005,30006]) j;

INSERT INTO areas(item_id,iso_codes) VALUES(1043,'{QQ}');
INSERT INTO artists(item_id,area_id,begin_area_id,type_id,country_id,ended,end_date,latest_release)
VALUES(1001,1043,1043,30007,30004,true,'2015','2001-02-03'),(1002,NULL,NULL,30007,NULL,false,NULL,NULL);
INSERT INTO artist_credits(id) VALUES(30001);
INSERT INTO artist_credit_names(artist_credit_id,artist_id,position,name) VALUES(30001,1001,0,'Someone');
INSERT INTO albums(item_id,artist_credit_id,type_id) VALUES(1003,30001,30008);
INSERT INTO releases(item_id,album_id,artist_credit_id,type_id,status_id,language_id,country_id,barcode)
VALUES(1004,1003,30001,30008,30009,30003,30004,'0000000000000');
INSERT INTO songs(item_id,artist_credit_id,length_ms,is_video,isrcs)
VALUES(1005,30001,180000,false,'{QQAAA0000001}');
INSERT INTO discs(id,release_id,position,track_count,format_id,title) VALUES(30001,1004,1,1,30013,'One');
INSERT INTO tracks(release_id,disc_id,song_id,artist_credit_id,length_ms,position,number,title)
VALUES(1004,30001,1005,30001,180000,1,'1','Anchor');
INSERT INTO labels(item_id) VALUES(1042);
INSERT INTO release_labels(release_id,label_id,position,catalog_number) VALUES(1004,1042,1,'CAT-1');
INSERT INTO lyrics(item_id,instrumental,provider,key,plain_checksum,synced_checksum)
VALUES(1005,false,'lrclib','1',decode(repeat('ab',32),'hex'),decode(repeat('cd',32),'hex'));
INSERT INTO link_types(id,from_kind,to_kind,musicbrainz_id,name)
VALUES(30001,'artist','artist',gen_random_uuid(),'collaboration');
INSERT INTO links(id,from_id,to_id,from_position,to_position,type_id) VALUES(30001,1001,1002,1,1,30001);
-- A title that MusicBrainz does not name is shown once a source answered.
INSERT INTO sources(item_id,provider,section,key,state,checked_at)
SELECT id,'tmdb',kind::text,id::text,'ready',now() FROM items
WHERE id NOT IN (SELECT item_id FROM musicbrainz_records);
