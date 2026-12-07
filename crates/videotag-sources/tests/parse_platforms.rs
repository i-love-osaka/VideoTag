//! Fixture tests for the TheTVDB and Bangumi parsers, against
//! hand-written responses in the shapes those APIs return
//! (TVDB API v4 envelope with `data`/`links`; Bangumi API v0
//! search / subject / episodes payloads).

use videotag_sources::{bangumi, pick_best, tvdb, IdPlatform, MediaType};

fn load_json(name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("fixture present");
    serde_json::from_str(&text).expect("fixture is JSON")
}

// ---------------------------------------------------------------------------
// TheTVDB

#[test]
fn tvdb_login_token_parses() {
    let v = serde_json::json!({
        "status": "success",
        "data": { "token": "eyJhbGciOiJIUzI1NiJ9.fake.token" }
    });
    assert_eq!(
        tvdb::parse_login_token(&v).as_deref(),
        Some("eyJhbGciOiJIUzI1NiJ9.fake.token")
    );
    let no_token = serde_json::json!({ "status": "success", "data": {} });
    assert_eq!(tvdb::parse_login_token(&no_token), None);
}

#[test]
fn tvdb_search_fixture() {
    let cands = tvdb::parse_search_results(&load_json("tvdb_search.json"), MediaType::Tv);
    assert_eq!(cands.len(), 2);
    let c = &cands[0];
    assert_eq!(c.id, 78801); // spelled as a string in the payload
    assert_eq!(c.source, IdPlatform::Tvdb);
    assert_eq!(c.media_type, MediaType::Tv);
    assert_eq!(c.title, "101次求婚");
    assert_eq!(c.original_title, "101次求婚");
    assert_eq!(c.year, Some(1991));
    // The overview map resolves to a real translation.
    assert!(c.overview.contains("middle-aged"));
    // TVDB never carries a user rating.
    assert_eq!(c.vote_average, 0.0);
    assert_eq!(c.vote_count, 0);
    // Search results leave the English slot to the detail lookup.
    assert!(c.english_title.is_empty());
    // A numeric tvdb_id parses too.
    assert_eq!(cands[1].id, 255316);
    assert_eq!(cands[1].year, Some(2012));
}

#[test]
fn tvdb_series_extended_prefers_chinese_translation() {
    let v = load_json("tvdb_series_extended.json");
    let zh = tvdb::parse_extended(&v, MediaType::Tv, true).expect("extended parses");
    assert_eq!(zh.id, 78801);
    assert_eq!(zh.title, "101次求婚");
    assert_eq!(zh.original_title, "The 101st Proposal");
    assert_eq!(zh.english_title, "The 101st Proposal");
    assert_eq!(zh.year, Some(1991));
    assert!(zh.overview.contains("星野达郎"));
    assert_eq!(zh.vote_count, 0);

    let en = tvdb::parse_extended(&v, MediaType::Tv, false).expect("extended parses");
    assert_eq!(en.title, "The 101st Proposal");
    assert_eq!(en.year, Some(1991));
}

#[test]
fn tvdb_movie_extended_fixture() {
    let c = tvdb::parse_extended(
        &load_json("tvdb_movie_extended.json"),
        MediaType::Movie,
        true,
    )
    .expect("movie extended parses");
    assert_eq!(c.id, 1181);
    assert_eq!(c.media_type, MediaType::Movie);
    assert_eq!(c.title, "乔布斯");
    assert_eq!(c.original_title, "Jobs");
    assert_eq!(c.english_title, "Jobs");
    assert_eq!(c.year, Some(2013));
}

#[test]
fn tvdb_episodes_page_fixture() {
    let (eps, next) = tvdb::parse_episodes_page(&load_json("tvdb_episodes.json"));
    assert_eq!(next, None);
    assert_eq!(eps.len(), 4);
    let s1: Vec<_> = eps.iter().filter(|(s, _)| *s == 1).collect();
    assert_eq!(s1.len(), 3);
    assert_eq!(s1[0].1.number, 1);
    assert_eq!(s1[0].1.title, "第一乐章：宿命的相亲");
    assert_eq!(s1[0].1.air_date.as_deref(), Some("1991-07-01"));
    // An empty `aired` string becomes None.
    assert_eq!(s1[2].1.air_date, None);
    // Season 0 (specials) is bucketed like any other season.
    let s0: Vec<_> = eps.iter().filter(|(s, _)| *s == 0).collect();
    assert_eq!(s0.len(), 1);
    assert_eq!(s0[0].1.title, "圣诞特别篇");
}

#[test]
fn tvdb_fill_episode_gaps_from_english() {
    use videotag_sources::Episode;
    // Chinese listing: episode present, title untranslated (""),
    // date known. English listing supplies the title.
    let mut primary = vec![(
        1u32,
        vec![
            Episode {
                number: 1,
                title: String::new(),
                air_date: Some("2004-10-03".into()),
                overview: String::new(),
            },
            Episode {
                number: 2,
                title: "主妇的抉择".into(),
                air_date: None,
                overview: String::new(),
            },
        ],
    )];
    let fallback = vec![(
        1u32,
        vec![
            Episode {
                number: 1,
                title: "Pilot".into(),
                air_date: Some("2004-10-03".into()),
                overview: String::new(),
            },
            Episode {
                number: 2,
                title: "Ah, But Underneath".into(),
                air_date: Some("2004-10-10".into()),
                overview: String::new(),
            },
        ],
    )];
    tvdb::fill_episode_gaps(&mut primary, &fallback);
    assert_eq!(primary[0].1[0].title, "Pilot");
    // Existing Chinese data is never overwritten.
    assert_eq!(primary[0].1[1].title, "主妇的抉择");
    assert_eq!(primary[0].1[1].air_date.as_deref(), Some("2004-10-10"));
}

#[test]
fn tvdb_pick_best_over_search_fixture() {
    let cands = tvdb::parse_search_results(&load_json("tvdb_search.json"), MediaType::Tv);
    assert_eq!(pick_best(&cands, "101次求婚", Some(1991)), Some(0));
}

// ---------------------------------------------------------------------------
// Bangumi

#[test]
fn bgm_search_fixture_chinese() {
    let cands = bangumi::parse_search_results(&load_json("bgm_search.json"), true);
    assert_eq!(cands.len(), 2);
    let c = &cands[0];
    assert_eq!(c.id, 64131);
    assert_eq!(c.source, IdPlatform::Bangumi);
    assert_eq!(c.media_type, MediaType::Tv);
    assert_eq!(c.title, "进击的巨人");
    assert_eq!(c.original_title, "進撃の巨人");
    // The folder's "(English)" slot takes the original name.
    assert_eq!(c.english_title, "進撃の巨人");
    assert_eq!(c.year, Some(2013));
    // Real user ratings, unlike TVDB.
    assert_eq!(c.vote_average, 8.4);
    assert_eq!(c.vote_count, 5210);
    // A subject with no Chinese name falls back to the original.
    assert_eq!(cands[1].title, "進撃の巨人 総集編");
}

#[test]
fn bgm_search_fixture_english_mode_leads_with_original() {
    let cands = bangumi::parse_search_results(&load_json("bgm_search.json"), false);
    assert_eq!(cands[0].title, "進撃の巨人");
}

#[test]
fn bgm_subject_detail_fixture() {
    let c = bangumi::parse_subject(&load_json("bgm_subject.json"), true).expect("subject parses");
    assert_eq!(c.id, 64131);
    assert_eq!(c.title, "进击的巨人");
    assert_eq!(c.year, Some(2013));
    assert_eq!(c.vote_average, 8.4);
    assert_eq!(c.vote_count, 5210);
    assert!(c.overview.contains("巨人"));
}

#[test]
fn bgm_subject_carries_poster_and_meta_tag_genres() {
    // Subject detail shape (v0): `images` holds several sizes,
    // `meta_tags` are the curated labels used as genres.
    let v = serde_json::json!({
        "id": 64131,
        "name": "進撃の巨人",
        "name_cn": "进击的巨人",
        "date": "2013-04-06",
        "summary": "巨人",
        "images": {
            "large": "https://lain.bgm.tv/pic/cover/l/c2/2e/64131.jpg",
            "common": "https://lain.bgm.tv/pic/cover/c/c2/2e/64131.jpg"
        },
        "meta_tags": ["漫画改", "热血"],
        "rating": { "score": 8.4, "total": 5210 }
    });
    let c = bangumi::parse_subject(&v, true).expect("subject parses");
    assert_eq!(
        c.poster_path,
        "https://lain.bgm.tv/pic/cover/l/c2/2e/64131.jpg"
    );
    assert_eq!(c.genres, vec!["漫画改".to_string(), "热血".to_string()]);
    // A subject with only the common size still yields a poster.
    let v2 = serde_json::json!({
        "id": 2,
        "name": "x",
        "images": { "common": "https://lain.bgm.tv/pic/cover/c/x.jpg" }
    });
    let c2 = bangumi::parse_subject(&v2, true).expect("subject parses");
    assert_eq!(c2.poster_path, "https://lain.bgm.tv/pic/cover/c/x.jpg");
    assert!(c2.genres.is_empty());
}

#[test]
fn bgm_characters_and_persons_parse_into_cast_and_directors() {
    let chars = serde_json::json!([
        {
            "name": "艾伦·耶格尔",
            "relation": "主角",
            "actors": [{ "name": "梶裕贵" }]
        },
        {
            "name": "无声角色",
            "relation": "配角",
            "actors": []
        }
    ]);
    let cast = bangumi::parse_characters(&chars);
    assert_eq!(
        cast,
        vec![("梶裕贵".to_string(), "艾伦·耶格尔".to_string())]
    );
    let persons = serde_json::json!([
        { "name": "荒木哲郎", "relation": "导演" },
        { "name": "荒木哲郎", "relation": "监督" },
        { "name": "梶裕贵", "relation": "演员" },
        { "name": "某作画", "relation": "作画监督" }
    ]);
    let (directors, pcast) = bangumi::parse_persons(&persons);
    assert_eq!(directors, vec!["荒木哲郎".to_string()]);
    assert_eq!(pcast, vec![("梶裕贵".to_string(), String::new())]);
}

#[test]
fn bgm_episodes_page_fixture() {
    let (eps, total) = bangumi::parse_episodes_page(&load_json("bgm_episodes.json"));
    assert_eq!(total, 25);
    // The type-1 (SP) row and the ep-less 2.5 row are skipped.
    assert_eq!(eps.len(), 2);
    assert_eq!(eps[0].number, 1);
    assert_eq!(eps[0].title, "致二千年后的你");
    assert_eq!(eps[0].air_date.as_deref(), Some("2013-04-06"));
    // An empty name_cn falls back to the original name.
    assert_eq!(eps[1].number, 2);
    assert_eq!(eps[1].title, "その日 ―シガンシナ陥落②―");
}

#[test]
fn bgm_pick_best_over_search_fixture() {
    let cands = bangumi::parse_search_results(&load_json("bgm_search.json"), true);
    assert_eq!(pick_best(&cands, "进击的巨人", Some(2013)), Some(0));
}

#[test]
fn malformed_platform_payloads_yield_nothing() {
    let junk = serde_json::json!({ "data": "not-an-array" });
    assert!(tvdb::parse_search_results(&junk, MediaType::Tv).is_empty());
    assert!(bangumi::parse_search_results(&junk, true).is_empty());
    let no_id = serde_json::json!({ "data": { "name": "no id" } });
    assert!(tvdb::parse_extended(&no_id, MediaType::Tv, true).is_none());
    let no_id = serde_json::json!({ "name": "no id" });
    assert!(bangumi::parse_subject(&no_id, true).is_none());
}

#[test]
fn tvdb_extended_carries_artwork_genres_and_people() {
    // The extended record as TVDB v4 returns it: primary
    // `image`, an `artworks` list typed by the TVDB artwork
    // table (movie poster 14, background 15, clear-logo 25),
    // `genres`, and `characters` with personName/peopleType.
    let v = serde_json::json!({
        "data": {
            "id": 1238121,
            "name": "Little Garlic",
            "image": "https://artworks.thetvdb.com/banners/movies/1/poster.jpg",
            "artworks": [
                { "type": 15, "image": "https://artworks.thetvdb.com/banners/movies/1/bg.jpg", "language": null, "score": 12.0 },
                { "type": 25, "image": "https://artworks.thetvdb.com/banners/movies/1/logo-en.png", "language": "eng", "score": 3.0 },
                { "type": 25, "image": "https://artworks.thetvdb.com/banners/movies/1/logo-zh.png", "language": "zho", "score": 9.0 }
            ],
            "genres": [ { "id": 19, "name": "Drama" } ],
            "characters": [
                { "name": "Grandpa", "personName": "Fan Wei", "peopleType": "Actor" },
                { "name": "", "personName": "Marc Webb", "peopleType": "Director" }
            ]
        }
    });
    let zh = tvdb::parse_extended(&v, MediaType::Movie, true).expect("extended parses");
    assert_eq!(
        zh.poster_path,
        "https://artworks.thetvdb.com/banners/movies/1/poster.jpg"
    );
    assert_eq!(
        zh.backdrop_path,
        "https://artworks.thetvdb.com/banners/movies/1/bg.jpg"
    );
    // Chinese lookups prefer the zho logo despite its score.
    assert_eq!(
        zh.logo_path,
        "https://artworks.thetvdb.com/banners/movies/1/logo-zh.png"
    );
    assert_eq!(zh.genres, vec!["Drama".to_string()]);
    assert_eq!(zh.directors, vec!["Marc Webb".to_string()]);
    assert_eq!(
        zh.cast,
        vec![("Fan Wei".to_string(), "Grandpa".to_string())]
    );
    // The artwork URL builders pass absolute URLs through.
    assert_eq!(
        videotag_sources::poster_url(&zh.poster_path).as_deref(),
        Some("https://artworks.thetvdb.com/banners/movies/1/poster.jpg")
    );
}
