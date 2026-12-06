use pd_model::GameFormat;
use pd_parsers::group_a::ps_common::detect_tournament_format;

// PSG-5: a title word that merely starts with "ko" must not make the tournament PKO.
#[test]
fn title_word_starting_with_ko_is_not_pko() {
    for title in [
        "Kobe Memorial $10",
        "Sunday Kobe Memorial $10",
        "$5 Kong Freeroll",
        "Big Korea Open",
        "Sunday-Kobe Special",
        "Sunday Kosovo Open",
    ] {
        assert_eq!(
            detect_tournament_format(title, false, 0),
            GameFormat::Mtt,
            "title {title:?}"
        );
    }
}

// PSG-5: KO / PKO / Knockout / Bounty as words are still PKO.
#[test]
fn title_ko_words_are_still_pko() {
    for title in [
        "Sunday KO $10",
        "Sunday Special KO",
        "Sunday-KO $10",
        "KO: Sunday",
        "Sunday PKO",
        "Progressive Knockout",
        "Bounty Hunters",
        "Mini KOs $5",
        "$5 KO7 Turbo",
    ] {
        assert_eq!(
            detect_tournament_format(title, false, 0),
            GameFormat::Pko,
            "title {title:?}"
        );
    }
}

// PSG-5: seat bounties or a bounty pool keep the tournament PKO whatever the title says.
#[test]
fn bounties_make_pko_even_with_kobe_title() {
    assert_eq!(detect_tournament_format("Kobe Memorial $10", true, 0), GameFormat::Pko);
    assert_eq!(detect_tournament_format("Kobe Memorial $10", false, 500), GameFormat::Pko);
}
