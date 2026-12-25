use crate::group_a::ps_common::{
    build_exact_layers_and_collected, is_summary_monetary_line, parse_required_leading_units,
    parse_summary_pot_line_strict, strip_action_keyword_ws,
    validate_reported_pot_and_buckets_with_options, StreetProgression, SummaryPotLine,
};
use crate::group_b::common::{
    detect_currency, detect_game_type, parse_ps_like_hand, parse_timestamp_utc, table_has_prefix,
    PsLikeOptions,
};
use crate::tournament_meta::{
    currency_from_code, detect_tournament_format_canonical, parse_tournament_buyin_with_context,
    ParsedBuyin,
};
use crate::RoomParser;
use pd_model::{
    parse_units, ActionKind, BoardSet, Card, Currency, GameFormat, GameType, HoleCards,
    QuarantineReason, RawEvent, RawParsedHand, RawSeat, Room, Street, Units,
};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::{HashMap, HashSet};

/// iPoker parser supporting:
/// - Native iPoker XML (`<root>` or `<session>` or `<game gamecode="...">`) via `quick-xml`
/// - H2N4 text format (`IPoker Hand #...`) & H2N3 converted (`PokerStars Hand #...` + `Table 'IP_...'`)
///
/// Key iPoker invariants handled:
/// - Action codes `0` (fold), `1` (SB), `2` (BB), `3` (call), `4` (check), `5` (bet),
///   `7` (all-in), `15` (ante), `23` (raise to), plus dead-blind codes `6`/`16`.
/// - Suit-first card notation (`H9`, `C10`, `SA`) via `Card::parse`, skipping unknown `X X`.
/// - Winner mucks hand (preserves hero hole cards and pot collection cleanly).
/// - Missing `Uncalled bet` calculation (`top1_put - top2_put`), cash rake reconciliation.
/// - Dead SB and HU BTN=SB.
pub struct IPokerParser;

impl RoomParser for IPokerParser {
    fn room(&self) -> Room {
        Room::IPoker
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}').trim_start();
        if trimmed.is_empty() {
            return false;
        }
        // Native iPoker XML
        if trimmed.starts_with('<')
            && (trimmed.contains("<game ") || trimmed.contains("<session") || trimmed.contains("<root>"))
        {
            return true;
        }
        let first = trimmed.lines().next().unwrap_or("").trim();
        if first.starts_with("IPoker Hand #")
            || first.starts_with("iPoker Hand #")
            || first.starts_with("GAME #")
        {
            return true;
        }
        if (first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #"))
            && table_has_prefix(trimmed, "IP_")
        {
            return true;
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        let trimmed = raw_hand.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('<') {
            let mut results = parse_xml_session(trimmed);
            if results.is_empty() {
                return Err(QuarantineReason::ParseError(
                    "iPoker XML contained no <game> elements".into(),
                ));
            }
            return results.remove(0);
        }
        let first = trimmed.lines().next().unwrap_or("").trim();
        if first.starts_with("GAME #") {
            return parse_hm3_ipoker_text(trimmed);
        }
        parse_ps_like_hand(
            trimmed,
            Room::IPoker,
            PsLikeOptions {
                normalize_hu_allin_raise: false,
                infer_missing_uncalled: true,
            },
        )
    }
}

#[derive(Default, Clone, Debug)]
struct SessionMeta {
    has_session_header: bool,
    open_tag_raw: String,
    close_tag_raw: String,
    general_raw: String,
    nickname: String,
    tournament_code: String,
    tournament_name: String,
    table_name: String,
    table_size: u8,
    buyin: String,
    currency: String,
    tournament_currency: String,
    game_type: String,
}

#[derive(Default, Clone, Debug)]
struct XmlPlayer {
    seat_no: u8,
    name: String,
    chips: Units,
    bet: Option<Units>,
    win: Units,
    rakeamount: Option<Units>,
    dealer: bool,
}

#[derive(Clone, Debug)]
struct XmlAction {
    no: u32,
    player: String,
    action_type: i32,
    sum: Units,
}

#[derive(Clone, Debug)]
struct XmlCards {
    card_type: String,
    player: String,
    text: String,
}

#[derive(Default, Clone, Debug)]
struct XmlRound {
    no: u32,
    cards: Vec<XmlCards>,
    actions: Vec<XmlAction>,
}

#[derive(Default, Clone, Debug)]
struct XmlGame {
    gamecode: String,
    startdate: String,
    sb: Units,
    bb: Units,
    ante: Units,
    has_sb: bool,
    has_bb: bool,
    has_ante: bool,
    rake: Option<Units>,
    rake_error: Option<String>,
    attr_error: Option<String>,
    has_tourney_player_attrs: bool,
    has_currency_or_cash_marker: bool,
    detected_currency: Option<Currency>,
    players: Vec<XmlPlayer>,
    rounds: Vec<XmlRound>,
    raw_snippet: String,
}

fn truncated_game_error(game: &XmlGame) -> QuarantineReason {
    QuarantineReason::ParseError(format!(
        "iPoker XML <game gamecode=\"{}\"> is cut off: no closing </game>",
        game.gamecode
    ))
}

fn is_singleton_monetary_tag(tag: &str) -> bool {
    matches!(tag, "rake" | "smallblind" | "bigblind" | "ante")
}

/// Parse an entire iPoker XML document (which may contain one or more `<root>`/`<session>` blocks,
/// each with one or more `<game>` elements) into individual `RawParsedHand` results.
pub fn parse_xml_session(xml: &str) -> Vec<Result<RawParsedHand, QuarantineReason>> {
    let mut reader = Reader::from_str(xml);
    // Trim the complete value, preserving spaces between text and CDATA.
    reader.config_mut().trim_text(false);
    reader.config_mut().check_end_names = false;

    let mut results: Vec<Result<RawParsedHand, QuarantineReason>> = Vec::new();
    let mut session = SessionMeta::default();
    let mut in_session_general = false;
    let mut in_game = false;
    let mut in_game_general = false;
    let mut cur_game = XmlGame::default();
    let mut cur_round: Option<XmlRound> = None;
    let mut tag_stack: Vec<String> = Vec::with_capacity(8);
    let mut tag_text = String::new();
    let mut pending_cards: Option<XmlCards> = None;
    let mut session_gen_start: usize = 0;
    let mut game_start_byte: usize = 0;

    let mut buf = Vec::new();
    loop {
        let pos_before = reader.buffer_position() as usize;
        // CDATA is literal XML text. Escape it before the shared text branch unescapes
        // entities so e.g. a literal "&" in a nickname survives unchanged.
        let event = match reader.read_event_into(&mut buf) {
            Ok(Event::CData(data)) => data.escape().map(Event::Text).map_err(Into::into),
            other => other,
        };
        match event {
            Ok(Event::Start(ref e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if in_game_general {
                    if let Some(parent) = tag_stack.last().filter(|p| is_singleton_monetary_tag(p))
                    {
                        let msg = format!(
                            "unexpected nested element <{name}> inside <{parent}>"
                        );
                        if parent == "rake" {
                            cur_game.rake_error.get_or_insert(msg);
                        } else {
                            cur_game.attr_error.get_or_insert(msg);
                        }
                    }
                }
                // The next record starts while a game is still open: that game was cut off.
                if in_game && matches!(name.as_str(), "root" | "session" | "game") {
                    results.push(Err(truncated_game_error(&cur_game)));
                    in_game = false;
                    in_game_general = false;
                    cur_round = None;
                    pending_cards = None;
                    tag_stack.clear();
                }
                match name.as_str() {
                    "root" | "session" => {
                        session = SessionMeta::default();
                        session.has_session_header = true;
                        let tag_end = (reader.buffer_position() as usize).min(xml.len());
                        if let Some(raw_open) = xml.get(pos_before..tag_end) {
                            if let Some(lt) = raw_open.find('<') {
                                session.open_tag_raw = raw_open[lt..].trim().to_string();
                            }
                        }
                        if session.open_tag_raw.is_empty() {
                            session.open_tag_raw = format!("<{name}>");
                        }
                        session.close_tag_raw = format!("</{name}>");
                    }
                    "general" => {
                        if in_game {
                            in_game_general = true;
                        } else {
                            in_session_general = true;
                            session_gen_start = pos_before;
                        }
                    }
                    "game" => {
                        in_game = true;
                        in_game_general = false;
                        cur_game = XmlGame::default();
                        game_start_byte = pos_before;
                        for attr_res in e.attributes() {
                            match attr_res {
                                Ok(attr) if attr.key.as_ref() == b"gamecode" => {
                                    match attr.unescape_value() {
                                        Ok(v) => cur_game.gamecode = v.into_owned(),
                                        Err(err) => {
                                            cur_game.attr_error.get_or_insert_with(|| {
                                                format!("malformed <game> gamecode attribute: {err}")
                                            });
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    cur_game.attr_error.get_or_insert_with(|| {
                                        format!("malformed <game> XML attribute: {err}")
                                    });
                                }
                            }
                        }
                    }
                    "player" if in_game_general => {
                        let (p_opt, is_tour_attrs, is_cash_marker, p_cur, p_err) =
                            parse_xml_player_attrs(e);
                        if let Some(err) = p_err {
                            cur_game.attr_error.get_or_insert(err);
                        }
                        cur_game.has_tourney_player_attrs |= is_tour_attrs;
                        cur_game.has_currency_or_cash_marker |= is_cash_marker;
                        if let Some(c) = p_cur {
                            cur_game.detected_currency.get_or_insert(c);
                        }
                        if let Some(p) = p_opt {
                            cur_game.players.push(p);
                        }
                    }
                    "round" if in_game => {
                        let mut rno = 0u32;
                        for attr_res in e.attributes() {
                            match attr_res {
                                Ok(attr) => match attr.unescape_value() {
                                    Ok(v) => {
                                        if attr.key.as_ref() == b"no" {
                                            rno = v.trim().parse::<u32>().unwrap_or(0);
                                        }
                                    }
                                    Err(err) => {
                                        cur_game.attr_error.get_or_insert_with(|| {
                                            format!("malformed <round> XML attribute escape: {err}")
                                        });
                                    }
                                },
                                Err(err) => {
                                    cur_game.attr_error.get_or_insert_with(|| {
                                        format!("malformed <round> XML attribute: {err}")
                                    });
                                }
                            }
                        }
                        cur_round = Some(XmlRound {
                            no: rno,
                            cards: Vec::new(),
                            actions: Vec::new(),
                        });
                    }
                    "cards" if cur_round.is_some() => {
                        let mut ctype = String::new();
                        let mut player = String::new();
                        for attr_res in e.attributes() {
                            match attr_res {
                                Ok(attr) => match attr.unescape_value() {
                                    Ok(v) => match attr.key.as_ref() {
                                        b"type" => ctype = v.into_owned(),
                                        b"player" => player = v.into_owned(),
                                        _ => {}
                                    },
                                    Err(err) => {
                                        cur_game.attr_error.get_or_insert_with(|| {
                                            format!("malformed <cards> XML escape: {err}")
                                        });
                                    }
                                },
                                Err(err) => {
                                    cur_game.attr_error.get_or_insert_with(|| {
                                        format!("malformed <cards> XML attribute: {err}")
                                    });
                                }
                            }
                        }
                        pending_cards = Some(XmlCards {
                            card_type: ctype,
                            player,
                            text: String::new(),
                        });
                    }
                    "action" if in_game => {
                        if let Some(r) = cur_round.as_mut() {
                            let (act_opt, act_cur, a_err) = parse_xml_action_attrs(e);
                            if let Some(err) = a_err {
                                cur_game.attr_error.get_or_insert(err);
                            }
                            if let Some(c) = act_cur {
                                cur_game.has_currency_or_cash_marker = true;
                                cur_game.detected_currency.get_or_insert(c);
                            }
                            if let Some(act) = act_opt {
                                r.actions.push(act);
                            }
                        } else {
                            cur_game
                                .attr_error
                                .get_or_insert_with(|| "iPoker XML <action> outside <round>".to_string());
                        }
                    }
                    _ => {}
                }
                tag_stack.push(name);
                tag_text.clear();
            }
            Ok(Event::Empty(ref e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if in_game_general {
                    if let Some(parent) = tag_stack.last().filter(|p| is_singleton_monetary_tag(p))
                    {
                        let msg = format!(
                            "unexpected nested element <{name}/> inside <{parent}>"
                        );
                        if parent == "rake" {
                            cur_game.rake_error.get_or_insert(msg);
                        } else {
                            cur_game.attr_error.get_or_insert(msg);
                        }
                    }
                }
                if name == "player" && in_game_general {
                    let (p_opt, is_tour_attrs, is_cash_marker, p_cur, p_err) =
                        parse_xml_player_attrs(e);
                    if let Some(err) = p_err {
                        cur_game.attr_error.get_or_insert(err);
                    }
                    cur_game.has_tourney_player_attrs |= is_tour_attrs;
                    cur_game.has_currency_or_cash_marker |= is_cash_marker;
                    if let Some(c) = p_cur {
                        cur_game.detected_currency.get_or_insert(c);
                    }
                    if let Some(p) = p_opt {
                        cur_game.players.push(p);
                    }
                } else if name == "action" && in_game {
                    if let Some(r) = cur_round.as_mut() {
                        let (act_opt, act_cur, a_err) = parse_xml_action_attrs(e);
                        if let Some(err) = a_err {
                            cur_game.attr_error.get_or_insert(err);
                        }
                        if let Some(c) = act_cur {
                            cur_game.has_currency_or_cash_marker = true;
                            cur_game.detected_currency.get_or_insert(c);
                        }
                        if let Some(act) = act_opt {
                            r.actions.push(act);
                        }
                    } else {
                        cur_game
                            .attr_error
                            .get_or_insert_with(|| "iPoker XML <action> outside <round>".to_string());
                    }
                } else if name == "rake" && in_game_general {
                    cur_game
                        .rake_error
                        .get_or_insert_with(|| "empty <rake> declaration".to_string());
                } else if in_game_general && matches!(name.as_str(), "smallblind" | "bigblind" | "ante") {
                    cur_game
                        .attr_error
                        .get_or_insert_with(|| format!("empty <{name}> declaration"));
                }
            }
            Ok(Event::Text(ref e)) if pending_cards.is_some() || !tag_stack.is_empty() => {
                match e.unescape() {
                    Ok(txt) => {
                        if let Some(ref mut pc) = pending_cards {
                            pc.text.push_str(&txt);
                        } else {
                            tag_text.push_str(&txt);
                        }
                    }
                    Err(err) => {
                        cur_game.attr_error.get_or_insert_with(|| {
                            format!("malformed XML text escape: {err}")
                        });
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let end_name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let cur_tag = if let Some(pos) = tag_stack.iter().rposition(|t| t == &end_name) {
                    tag_stack.truncate(pos);
                    end_name.clone()
                } else {
                    tag_stack.pop().unwrap_or_default()
                };
                let txt = tag_text.trim().to_owned();
                tag_text.clear();
                if in_session_general && !txt.is_empty() {
                    match cur_tag.as_str() {
                        "nickname" => session.nickname = txt,
                        "tournamentcode" => session.tournament_code = txt,
                        "tournamentname" => session.tournament_name = txt,
                        "tablename" => session.table_name = txt,
                        "tablesize" => session.table_size = txt.trim().parse::<u8>().unwrap_or(0),
                        "buyin" => session.buyin = txt,
                        "currency" => session.currency = txt,
                        "tablecurrency" => {
                            if session.currency.is_empty() {
                                session.currency = txt;
                            }
                        }
                        "tournamentcurrency" => session.tournament_currency = txt,
                        "gametype" => session.game_type = txt,
                        _ => {}
                    }
                } else if in_game_general && cur_tag == "rake" {
                    if let Some(c) = explicit_currency_marker(&txt) {
                        cur_game.has_currency_or_cash_marker = true;
                        cur_game.detected_currency.get_or_insert(c);
                    }
                    if cur_game.rake.is_some() {
                        cur_game
                            .rake_error
                            .get_or_insert_with(|| "duplicate <rake> declaration".to_string());
                    } else if txt.is_empty() {
                        cur_game
                            .rake_error
                            .get_or_insert_with(|| "empty <rake> declaration".to_string());
                    } else if let Some(r) = parse_units(&txt).filter(|&r| r >= 0) {
                        cur_game.rake = Some(r);
                    } else {
                        cur_game
                            .rake_error
                            .get_or_insert_with(|| format!("invalid <rake> value `{txt}`"));
                    }
                } else if in_game_general
                    && matches!(cur_tag.as_str(), "smallblind" | "bigblind" | "ante")
                {
                    if let Some(c) = explicit_currency_marker(&txt) {
                        cur_game.has_currency_or_cash_marker = true;
                        cur_game.detected_currency.get_or_insert(c);
                    }
                    let (seen, target) = match cur_tag.as_str() {
                        "smallblind" => (&mut cur_game.has_sb, &mut cur_game.sb),
                        "bigblind" => (&mut cur_game.has_bb, &mut cur_game.bb),
                        _ => (&mut cur_game.has_ante, &mut cur_game.ante),
                    };
                    if *seen {
                        cur_game
                            .attr_error
                            .get_or_insert_with(|| format!("duplicate <{cur_tag}> declaration"));
                    } else {
                        *seen = true;
                        if txt.is_empty() {
                            cur_game
                                .attr_error
                                .get_or_insert_with(|| format!("empty <{cur_tag}> declaration"));
                        } else if let Some(u) = parse_units(&txt).filter(|&u| u >= 0) {
                            *target = u;
                        } else {
                            cur_game.attr_error.get_or_insert_with(|| {
                                format!("invalid <{cur_tag}> value `{txt}`")
                            });
                        }
                    }
                } else if in_game_general && cur_tag == "startdate" && !txt.is_empty() {
                    cur_game.startdate = txt;
                }
                match end_name.as_str() {
                    "general" => {
                        if in_game_general {
                            in_game_general = false;
                        } else {
                            in_session_general = false;
                            let gen_end = (reader.buffer_position() as usize).min(xml.len());
                            if let Some(raw_gen) = xml.get(session_gen_start..gen_end) {
                                if let Some(lt) = raw_gen.find('<') {
                                    session.general_raw = raw_gen[lt..].trim().to_string();
                                }
                            }
                        }
                    }
                    "cards" => {
                        if let (Some(pc), Some(ref mut r)) = (pending_cards.take(), cur_round.as_mut()) {
                            r.cards.push(pc);
                        }
                    }
                    "round" => {
                        if let Some(r) = cur_round.take() {
                            cur_game.rounds.push(r);
                        }
                    }
                    "game" => {
                        if in_game {
                            let end_byte = (reader.buffer_position() as usize).min(xml.len());
                            if let Some(raw_game) = xml.get(game_start_byte..end_byte) {
                                let game_trimmed = raw_game
                                    .find('<')
                                    .map(|lt| raw_game[lt..].trim())
                                    .unwrap_or_else(|| raw_game.trim());
                                if session.has_session_header && !session.general_raw.is_empty() {
                                    let open = if session.open_tag_raw.is_empty() {
                                        "<session>"
                                    } else {
                                        session.open_tag_raw.as_str()
                                    };
                                    let close = if session.close_tag_raw.is_empty() {
                                        "</session>"
                                    } else {
                                        session.close_tag_raw.as_str()
                                    };
                                    let mut full = String::with_capacity(
                                        open.len()
                                            + session.general_raw.len()
                                            + game_trimmed.len()
                                            + close.len()
                                            + 6,
                                    );
                                    full.push_str(open);
                                    full.push('\n');
                                    full.push_str(&session.general_raw);
                                    full.push('\n');
                                    full.push_str(game_trimmed);
                                    full.push('\n');
                                    full.push_str(close);
                                    cur_game.raw_snippet = full;
                                } else {
                                    cur_game.raw_snippet = game_trimmed.to_string();
                                }
                            }
                            let built = build_ipoker_hand(&session, std::mem::take(&mut cur_game));
                            results.push(built);
                            in_game = false;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => {
                if in_game {
                    results.push(Err(truncated_game_error(&cur_game)));
                }
                break;
            }
            Err(err) => {
                results.push(Err(QuarantineReason::ParseError(format!(
                    "iPoker XML error: {err}"
                ))));
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    results
}

fn has_explicit_currency_marker(s: &str) -> bool {
    if s.chars()
        .any(|c| matches!(c, '€' | '$' | '£' | '¥' | '₽' | '₮'))
    {
        return true;
    }
    let lo = s.to_ascii_lowercase();
    lo.split(|c: char| !c.is_ascii_alphabetic()).any(|tok| {
        matches!(
            tok,
            "eur" | "usd" | "gbp" | "cad" | "cny" | "rub" | "usdt" | "sek" | "nok" | "dkk" | "chf"
        )
    })
}

fn explicit_currency_marker(s: &str) -> Option<Currency> {
    if has_explicit_currency_marker(s) {
        Some(detect_currency(s, false))
    } else {
        None
    }
}

fn parse_xml_player_attrs(
    e: &quick_xml::events::BytesStart<'_>,
) -> (Option<XmlPlayer>, bool, bool, Option<Currency>, Option<String>) {
    let mut p = XmlPlayer::default();
    let mut seat_attr_seen = false;
    let mut has_tourney_attrs = false;
    let mut has_cash_marker = false;
    let mut detected_currency: Option<Currency> = None;
    let mut attr_error: Option<String> = None;
    let mut seen_keys: HashSet<Vec<u8>> = HashSet::new();
    for attr_res in e.attributes() {
        let attr = match attr_res {
            Ok(a) => a,
            Err(err) => {
                attr_error.get_or_insert_with(|| format!("malformed XML player attribute: {err}"));
                continue;
            }
        };
        let key_lower: Vec<u8> = attr.key.as_ref().iter().map(|b| b.to_ascii_lowercase()).collect();
        if !seen_keys.insert(key_lower.clone()) {
            attr_error.get_or_insert_with(|| {
                format!("duplicate XML player attribute `{}`", String::from_utf8_lossy(&key_lower))
            });
            continue;
        }
        let val = match attr.unescape_value() {
            Ok(v) => v,
            Err(err) => {
                attr_error.get_or_insert_with(|| {
                    format!(
                        "malformed value for XML player attribute `{}`: {err}",
                        String::from_utf8_lossy(&key_lower)
                    )
                });
                continue;
            }
        };
        match key_lower.as_slice() {
            b"seat" => {
                seat_attr_seen = true;
                match val.trim().parse::<u8>() {
                    Ok(n) if n >= 1 => p.seat_no = n,
                    _ => {
                        attr_error.get_or_insert_with(|| {
                            format!("invalid XML player seat `{}`", val.trim())
                        });
                    }
                }
            }
            b"name" => p.name = val.trim().to_string(),
            b"chips" | b"bet" | b"win" | b"rakeamount" => {
                let is_rake = key_lower.as_slice() == b"rakeamount";
                let label = match key_lower.as_slice() {
                    b"chips" => "chips",
                    b"bet" => "bet",
                    b"win" => "win",
                    _ => "rakeamount",
                };
                if is_rake {
                    has_cash_marker = true;
                }
                if let Some(c) = explicit_currency_marker(&val) {
                    has_cash_marker = true;
                    detected_currency.get_or_insert(c);
                }
                if val.trim().is_empty() {
                    attr_error.get_or_insert_with(|| format!("empty player {label}"));
                } else if let Some(u) = parse_units(&val).filter(|&u| u >= 0) {
                    match key_lower.as_slice() {
                        b"chips" => p.chips = u,
                        b"bet" => p.bet = Some(u),
                        b"win" => p.win = u,
                        b"rakeamount" => p.rakeamount = Some(u),
                        _ => {}
                    }
                } else {
                    attr_error.get_or_insert_with(|| format!("invalid player {label} `{val}`"));
                }
            }
            b"dealer" => p.dealer = val.trim() == "1",
            b"addon" | b"rebuy" | b"reg_code" => has_tourney_attrs = true,
            _ => {}
        }
    }
    if !seat_attr_seen {
        attr_error.get_or_insert_with(|| "XML player element missing `seat` attribute".to_string());
    }
    let player_opt = if p.seat_no == 0 {
        None
    } else {
        if p.name.is_empty() {
            p.name = format!("__EMPTY_SEAT_{}", p.seat_no);
        }
        Some(p)
    };
    (player_opt, has_tourney_attrs, has_cash_marker, detected_currency, attr_error)
}

fn parse_xml_action_attrs(
    e: &quick_xml::events::BytesStart<'_>,
) -> (Option<XmlAction>, Option<Currency>, Option<String>) {
    let mut no = 0u32;
    let mut player = String::new();
    let mut action_type = -1i32;
    let mut sum: Units = 0;
    let mut detected_currency: Option<Currency> = None;
    let mut attr_error: Option<String> = None;
    let mut saw_type = false;
    let mut seen_keys: HashSet<Vec<u8>> = HashSet::new();
    for attr_res in e.attributes() {
        let attr = match attr_res {
            Ok(a) => a,
            Err(err) => {
                attr_error.get_or_insert_with(|| format!("malformed XML action attribute: {err}"));
                continue;
            }
        };
        let key_lower: Vec<u8> = attr.key.as_ref().iter().map(|b| b.to_ascii_lowercase()).collect();
        if !seen_keys.insert(key_lower.clone()) {
            attr_error.get_or_insert_with(|| {
                format!("duplicate XML action attribute `{}`", String::from_utf8_lossy(&key_lower))
            });
            continue;
        }
        let val = match attr.unescape_value() {
            Ok(v) => v,
            Err(err) => {
                attr_error.get_or_insert_with(|| {
                    format!(
                        "malformed value for XML action attribute `{}`: {err}",
                        String::from_utf8_lossy(&key_lower)
                    )
                });
                continue;
            }
        };
        match key_lower.as_slice() {
            b"no" => no = val.trim().parse::<u32>().unwrap_or(0),
            b"player" => player = val.trim().to_string(),
            b"type" => {
                saw_type = true;
                match val.trim().parse::<i32>() {
                    Ok(t) if t >= 0 => action_type = t,
                    _ => {
                        attr_error.get_or_insert_with(|| format!("invalid action type `{val}`"));
                    }
                }
            }
            b"sum" => {
                if let Some(c) = explicit_currency_marker(&val) {
                    detected_currency.get_or_insert(c);
                }
                if val.trim().is_empty() {
                    attr_error.get_or_insert_with(|| "empty action sum".to_string());
                } else if let Some(u) = parse_units(&val).filter(|&u| u >= 0) {
                    sum = u;
                } else {
                    attr_error.get_or_insert_with(|| format!("invalid action sum `{val}`"));
                }
            }
            _ => {}
        }
    }
    if !saw_type {
        attr_error.get_or_insert_with(|| "missing action type".to_string());
    }
    let act_opt = if action_type < 0 {
        None
    } else {
        Some(XmlAction {
            no,
            player,
            action_type,
            sum,
        })
    };
    (act_opt, detected_currency, attr_error)
}

fn build_ipoker_hand(
    session: &SessionMeta,
    mut game: XmlGame,
) -> Result<RawParsedHand, QuarantineReason> {
    if let Some(err) = game.rake_error.take().or_else(|| game.attr_error.take()) {
        return Err(QuarantineReason::ParseError(err));
    }
    if game.has_bb && game.bb <= 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }
    if !game.has_bb && (game.bb <= 0 || (game.sb > 0 && game.bb < game.sb)) {
        // Sometimes cash/Twister XML omits <bigblind> and only has blinds inside actions:
        // recover from type=2 (BB), type=1 (SB -> BB = 2*SB), or type=15 (ante -> HU short-stack fallback).
        // If type=2 was posted short all-in (< SB, or [SB, 2*SB) all-in), prefer 2*SB from SB.
        // Never overwrite explicit <smallblind> when game.has_sb is true (R14-P1-05).
        let mut max_ante: i64 = 0;
        let mut type2_bb: i64 = 0;
        let mut type2_player: Option<&str> = None;
        for r in &game.rounds {
            for a in &r.actions {
                if a.action_type == 2 && a.sum > type2_bb {
                    type2_bb = a.sum;
                    type2_player = Some(a.player.as_str());
                }
                if !game.has_sb && a.action_type == 1 && a.sum > game.sb {
                    game.sb = a.sum;
                }
                if a.action_type == 15 && a.sum > max_ante {
                    max_ante = a.sum;
                }
            }
        }
        let type2_bb_allin = type2_player.is_some_and(|pl| {
            let poster_ante: i64 = game
                .rounds
                .iter()
                .flat_map(|r| r.actions.iter())
                .filter(|a| a.action_type == 15 && a.player == pl)
                .map(|a| a.sum.max(0))
                .sum();
            game.players
                .iter()
                .any(|p| p.name == pl && p.chips > 0 && type2_bb.saturating_add(poster_ante) >= p.chips)
        });
        let type2_is_short_allin =
            type2_bb > 0 && game.sb > 0 && type2_bb < game.sb.saturating_mul(2) && type2_bb_allin;
        if game.sb > 0 && (type2_bb <= 0 || type2_bb < game.sb || type2_is_short_allin) {
            game.bb = game.sb.saturating_mul(2);
        } else if type2_bb > 0 {
            game.bb = type2_bb;
        }
        if game.bb <= 0 && max_ante > 0 {
            if !game.has_sb {
                game.sb = max_ante.saturating_mul(2);
            }
            game.bb = max_ante.saturating_mul(4);
        }
    }
    if !game.has_sb && game.sb <= 0 {
        for r in &game.rounds {
            for a in &r.actions {
                if a.action_type == 1 && a.sum > game.sb {
                    game.sb = a.sum;
                }
            }
        }
        if game.sb <= 0 && game.bb > 0 {
            game.sb = (game.bb / 2).max(1);
        }
    }
    if game.bb <= 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }
    if game.players.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    game.players.sort_by_key(|p| p.seat_no);
    game.rounds.sort_by_key(|r| r.no);

    let has_session_general = !session.general_raw.trim().is_empty();
    let mut is_tournament = if has_session_general {
        !session.tournament_code.is_empty() && session.tournament_code != "0"
    } else {
        // Bare `<game>` XML without enclosing `<session><general>` (including synthetic
        // `<session>\n<game>...\n</session>` emitted by `split_ipoker_xml_stream`): classify as
        // MTT when free of rake/currency and carrying tournament player attributes
        // (`addon`/`rebuy`/`reg_code`) or integer chip-scale `BB >= 200` + integer ante.
        game.rake.unwrap_or(0) == 0
            && !game.has_currency_or_cash_marker
            && (game.has_tourney_player_attrs
                || (game.ante > 0
                    && game.bb >= 200 * pd_model::UNIT_SCALE
                    && game.bb % pd_model::UNIT_SCALE == 0
                    && game.ante % pd_model::UNIT_SCALE == 0))
    };
    let has_session_tid = !session.tournament_code.is_empty() && session.tournament_code != "0";
    let tcur = currency_from_code(&session.tournament_currency);
    let sess_cur = currency_from_code(&session.currency);
    let xml_cur = if is_tournament && tcur != Currency::Chips {
        tcur
    } else if sess_cur != Currency::Chips {
        sess_cur
    } else {
        tcur
    };
    let pb = if is_tournament {
        parse_tournament_buyin_with_context(&session.buyin, xml_cur, !session.buyin.is_empty())
    } else {
        ParsedBuyin::UNKNOWN
    };
    let (buyin_cents, bounty_pool_cents) = (pb.buyin_cents, pb.bounty_pool_cents);
    let buyin_currency = pb.currency;
    let buyin_known = pb.known;

    let game_type = if session.game_type.is_empty() {
        GameType::Nlh
    } else {
        detect_game_type(&session.game_type)
    };
    let cash_fallback_currency = if !session.currency.is_empty() {
        detect_currency(&session.currency, false)
    } else if !session.buyin.is_empty() {
        detect_currency(&session.buyin, false)
    } else {
        game.detected_currency.unwrap_or(Currency::Eur)
    };
    let mut currency = if is_tournament {
        Currency::Chips
    } else {
        cash_fallback_currency
    };

    let button_seat = game
        .players
        .iter()
        .find(|p| p.dealer)
        .map(|p| p.seat_no)
        .unwrap_or(0);

    let n = game.players.len();
    let mut seats: Vec<RawSeat> = Vec::with_capacity(n);
    let mut name_to_idx: HashMap<String, usize> = HashMap::with_capacity(n);
    for (i, p) in game.players.iter().enumerate() {
        name_to_idx.insert(p.name.clone(), i);
        seats.push(RawSeat {
            seat_no: p.seat_no,
            player_name: p.name.clone(),
            starting_stack: p.chips,
            bounty: 0,
            hole_cards: HoleCards::EMPTY,
            is_hero: !session.nickname.is_empty()
                && session.nickname != "N/A"
                && p.name == session.nickname,
            is_sitting_out: false,
            showed_hand: false,
            mucked_hand: false,
        });
    }

    let mut stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut put: Vec<Units> = vec![0; n];
    let mut street_put: Vec<Units> = vec![0; n];
    let mut folded: Vec<bool> = vec![false; n];
    let mut uncalled_by_seat: Vec<Units> = vec![0; n];
    let mut ante_by_seat: Vec<Units> = vec![0; n];
    let mut uncalled_amt: Units = 0;
    let mut seat_active: Vec<bool> = vec![false; n];
    let mut max_bet: Units = 0;
    let mut current_street = Street::Preflop;
    let mut ante_units = game.ante;
    let mut sb_posts: Vec<(Units, bool)> = Vec::new();
    let mut bb_posts: Vec<(Units, bool)> = Vec::new();
    let mut ante_posts: Vec<(Units, bool)> = Vec::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut events: Vec<RawEvent> = Vec::new();
    let mut showed_other: HashSet<usize> = HashSet::new();

    let flush_uncalled = |street: Street,
                          seats: &[RawSeat],
                          folded: &[bool],
                          street_put: &mut [Units],
                          stacks: &mut [Units],
                          uncalled_by_seat: &mut [Units],
                          uncalled_amt: &mut Units,
                          events: &mut Vec<RawEvent>| {
        if !street.is_betting_street() || street_put.is_empty() {
            return;
        }
        let mut max1: Units = 0;
        let mut max2: Units = 0;
        let mut leader: Option<usize> = None;
        for (i, &b) in street_put.iter().enumerate() {
            if b > max1 {
                max2 = max1;
                max1 = b;
                leader = Some(i);
            } else if b > max2 {
                max2 = b;
            }
        }
        let excess = max1 - max2;
        if excess > 0 {
            if let Some(i) = leader {
                if !folded[i] {
                    stacks[i] += excess;
                    street_put[i] -= excess;
                    uncalled_by_seat[i] += excess;
                    *uncalled_amt += excess;
                    events.push(RawEvent::simple(
                        seats[i].seat_no,
                        street,
                        ActionKind::UncalledReturn,
                        excess,
                    ));
                }
            }
        }
    };

    for mut round in game.rounds {
        // Parse cards for this round
        for c in &round.cards {
            let ct = c.card_type.as_str();
            if ct.eq_ignore_ascii_case("Pocket") {
                if let Some(&idx) = name_to_idx.get(c.player.trim()) {
                    seat_active[idx] = true;
                }
                if !c.text.contains('X') && !c.text.trim().is_empty() {
                    let parsed: Vec<Card> = c
                        .text
                        .split_whitespace()
                        .filter_map(Card::parse)
                        .collect();
                    if !parsed.is_empty() {
                        if let Some(&idx) = name_to_idx.get(c.player.trim()) {
                            seats[idx].hole_cards = HoleCards::from_slice(&parsed);
                            if !seats[idx].is_hero {
                                showed_other.insert(idx);
                            }
                        }
                    }
                }
            } else if ct.eq_ignore_ascii_case("Flop") {
                let parsed: Vec<Card> = c.text.split_whitespace().filter_map(Card::parse).collect();
                street_prog.apply_street_board(0, Street::Flop, &parsed, &mut boards)?;
                flush_uncalled(
                    current_street,
                    &seats,
                    &folded,
                    &mut street_put,
                    &mut stacks,
                    &mut uncalled_by_seat,
                    &mut uncalled_amt,
                    &mut events,
                );
                current_street = Street::Flop;
                street_put.fill(0);
                max_bet = 0;
            } else if ct.eq_ignore_ascii_case("Turn") {
                let parsed: Vec<Card> = c.text.split_whitespace().filter_map(Card::parse).collect();
                street_prog.apply_street_board(0, Street::Turn, &parsed, &mut boards)?;
                flush_uncalled(
                    current_street,
                    &seats,
                    &folded,
                    &mut street_put,
                    &mut stacks,
                    &mut uncalled_by_seat,
                    &mut uncalled_amt,
                    &mut events,
                );
                current_street = Street::Turn;
                street_put.fill(0);
                max_bet = 0;
            } else if ct.eq_ignore_ascii_case("River") {
                let parsed: Vec<Card> = c.text.split_whitespace().filter_map(Card::parse).collect();
                street_prog.apply_street_board(0, Street::River, &parsed, &mut boards)?;
                flush_uncalled(
                    current_street,
                    &seats,
                    &folded,
                    &mut street_put,
                    &mut stacks,
                    &mut uncalled_by_seat,
                    &mut uncalled_amt,
                    &mut events,
                );
                current_street = Street::River;
                street_put.fill(0);
                max_bet = 0;
            }
        }

        // Actions sorted by `no`
        round.actions.sort_by_key(|a| a.no);
        for a in round.actions {
            let Some(&idx) = name_to_idx.get(a.player.as_str()) else {
                if matches!(a.action_type, 8..=14 | 17..=22) && a.sum == 0 {
                    continue;
                }
                return Err(QuarantineReason::ParseError(format!(
                    "iPoker XML action references unknown player `{}` (type={}, sum={})",
                    a.player, a.action_type, a.sum
                )));
            };
            let sno = seats[idx].seat_no;
            match a.action_type {
                15 => {
                    // Ante
                    seat_active[idx] = true;
                    if a.sum > stacks[idx] {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML ante sum ({}) exceeds player `{}` stack ({})",
                            a.sum, seats[idx].player_name, stacks[idx]
                        )));
                    }
                    if a.sum > ante_units {
                        ante_units = a.sum;
                    }
                    let add = a.sum.max(0);
                    stacks[idx] -= add;
                    put[idx] += add;
                    ante_by_seat[idx] += add;
                    ante_posts.push((add, stacks[idx] == 0));
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: Street::Preflop,
                        action: ActionKind::PostAnte,
                        amount: a.sum,
                        is_raise_to: false,
                        is_allin_marked: stacks[idx] == 0 && add > 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                1 => {
                    // Small blind
                    seat_active[idx] = true;
                    if a.sum > stacks[idx] {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML small blind sum ({}) exceeds player `{}` stack ({})",
                            a.sum, seats[idx].player_name, stacks[idx]
                        )));
                    }
                    let add = a.sum.max(0);
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    sb_posts.push((add, stacks[idx] == 0));
                    if street_put[idx] > max_bet {
                        max_bet = street_put[idx];
                    }
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: Street::Preflop,
                        action: ActionKind::PostSb,
                        amount: a.sum,
                        is_raise_to: false,
                        is_allin_marked: stacks[idx] == 0 && add > 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                2 => {
                    // Big blind
                    seat_active[idx] = true;
                    if a.sum > stacks[idx] {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML big blind sum ({}) exceeds player `{}` stack ({})",
                            a.sum, seats[idx].player_name, stacks[idx]
                        )));
                    }
                    let add = a.sum.max(0);
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    bb_posts.push((add, stacks[idx] == 0));
                    if street_put[idx] > max_bet {
                        max_bet = street_put[idx];
                    }
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: Street::Preflop,
                        action: ActionKind::PostBb,
                        amount: a.sum,
                        is_raise_to: false,
                        is_allin_marked: stacks[idx] == 0 && add > 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                6 | 16 => {
                    // Dead blind / live post out of turn
                    seat_active[idx] = true;
                    if a.sum > stacks[idx] {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML dead blind sum ({}) exceeds player `{}` stack ({})",
                            a.sum, seats[idx].player_name, stacks[idx]
                        )));
                    }
                    let add = a.sum.max(0);
                    stacks[idx] -= add;
                    put[idx] += add;
                    events.push(RawEvent::simple(
                        sno,
                        Street::Preflop,
                        ActionKind::PostDead,
                        a.sum,
                    ));
                }
                0 => {
                    // Fold
                    if a.sum != 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML fold action has non-zero sum ({})",
                            a.sum
                        )));
                    }
                    seat_active[idx] = true;
                    folded[idx] = true;
                    events.push(RawEvent::simple(sno, current_street, ActionKind::Fold, 0));
                }
                4 => {
                    // Check (R14-P1-07: must have zero sum AND zero owed chips to call)
                    let to_call = (max_bet - street_put[idx]).max(0);
                    if a.sum != 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML check action has non-zero sum ({})",
                            a.sum
                        )));
                    }
                    if to_call > 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML check action invalid for player `{}` while facing bet ({to_call} to call)",
                            seats[idx].player_name
                        )));
                    }
                    seat_active[idx] = true;
                    events.push(RawEvent::simple(sno, current_street, ActionKind::Check, 0));
                }
                3 => {
                    // Call (R14-P1-07: reject zero-cost call, call with nothing owed, under-call, and over-call).
                    // Note: when BB is posted short all-in (< game.bb) preflop, real iPoker XML writes
                    // callers' full big-blind call `sum = game.bb` rather than the capped short BB sum.
                    let has_short_bb = current_street == Street::Preflop
                        && bb_posts.iter().any(|&(amt, ai)| ai && amt < game.bb);
                    let eff_max_bet = if has_short_bb {
                        max_bet.max(game.bb)
                    } else {
                        max_bet
                    };
                    let to_call = (eff_max_bet - street_put[idx]).max(0);
                    if to_call <= 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML call action invalid for player `{}` with zero to call",
                            seats[idx].player_name
                        )));
                    }
                    if a.sum <= 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML call action has non-positive sum ({})",
                            a.sum
                        )));
                    }
                    if a.sum > stacks[idx] {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML call sum ({}) exceeds player `{}` stack ({})",
                            a.sum, seats[idx].player_name, stacks[idx]
                        )));
                    }
                    let expected_call = to_call.min(stacks[idx]);
                    let raw_max_call = ((max_bet - street_put[idx]).max(0)).min(stacks[idx]);
                    if a.sum != expected_call && !(has_short_bb && raw_max_call > 0 && a.sum == raw_max_call) {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML call sum ({}) does not match expected call ({expected_call}) for player `{}`",
                            a.sum, seats[idx].player_name
                        )));
                    }
                    seat_active[idx] = true;
                    let add = a.sum;
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] += add;
                    if street_put[idx] > max_bet {
                        max_bet = street_put[idx];
                    }
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::Call,
                        amount: add,
                        is_raise_to: false,
                        is_allin_marked: stacks[idx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
                5 | 23 | 7 => {
                    seat_active[idx] = true;
                    // 5 = Bet (sum is chips added)
                    // 23 = Raise (sum is target street total "to")
                    // 7 = All-in (prefer explicit `sum` when > 0 because HisHands/iPoker XML
                    //     can report `chips` inflated by BB while `sum` & `win` use exact chips added)
                    let add = match a.action_type {
                        23 => {
                            if a.sum <= street_put[idx] || (a.sum - street_put[idx]) > stacks[idx] {
                                return Err(QuarantineReason::ParseError(format!(
                                    "iPoker XML raise-to sum ({}) invalid for player `{}` (street_put={}, stack={})",
                                    a.sum, seats[idx].player_name, street_put[idx], stacks[idx]
                                )));
                            }
                            a.sum - street_put[idx]
                        }
                        7 => {
                            if a.sum < 0 || a.sum > stacks[idx] {
                                return Err(QuarantineReason::ParseError(format!(
                                    "iPoker XML all-in sum ({}) invalid for player `{}` stack ({})",
                                    a.sum, seats[idx].player_name, stacks[idx]
                                )));
                            }
                            let eff_add = if a.sum > 0 { a.sum } else { stacks[idx] };
                            if eff_add <= 0 {
                                return Err(QuarantineReason::ParseError(format!(
                                    "iPoker XML zero all-in sum for player `{}`",
                                    seats[idx].player_name
                                )));
                            }
                            eff_add
                        }
                        _ => {
                            if a.sum <= 0 || a.sum > stacks[idx] {
                                return Err(QuarantineReason::ParseError(format!(
                                    "iPoker XML bet sum ({}) invalid for player `{}` stack ({})",
                                    a.sum, seats[idx].player_name, stacks[idx]
                                )));
                            }
                            a.sum
                        }
                    };
                    let new_bet = street_put[idx] + add;
                    stacks[idx] -= add;
                    put[idx] += add;
                    street_put[idx] = new_bet;
                    let is_ai = stacks[idx] == 0 || a.action_type == 7;

                    if new_bet < max_bet && stacks[idx] > 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML action type={} undercalls max_bet={} with new_bet={} while not all-in for player `{}`",
                            a.action_type, max_bet, new_bet, seats[idx].player_name
                        )));
                    }
                    if new_bet <= max_bet {
                        events.push(RawEvent {
                            actor_seat: sno,
                            street: current_street,
                            action: ActionKind::Call,
                            amount: add,
                            is_raise_to: false,
                            is_allin_marked: is_ai,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        });
                    } else if max_bet == 0 {
                        max_bet = new_bet;
                        events.push(RawEvent {
                            actor_seat: sno,
                            street: current_street,
                            action: ActionKind::Bet,
                            amount: add,
                            is_raise_to: false,
                            is_allin_marked: is_ai,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        });
                    } else {
                        max_bet = new_bet;
                        events.push(RawEvent {
                            actor_seat: sno,
                            street: current_street,
                            action: ActionKind::Raise,
                            amount: new_bet,
                            is_raise_to: true,
                            is_allin_marked: is_ai,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        });
                    }
                }
                // Sit out / sit in / disconnect / timeout / chat codes -> safe ignore (zero sum only)
                8 | 9 | 10 | 11 | 12 | 13 | 14 | 17 | 18 | 19 | 20 | 21 | 22 => {
                    if a.sum != 0 {
                        return Err(QuarantineReason::ParseError(format!(
                            "iPoker XML status action type={} has nonzero sum ({}) for player `{}`",
                            a.action_type, a.sum, seats[idx].player_name
                        )));
                    }
                }
                other => {
                    return Err(QuarantineReason::InvalidAction(format!(
                        "unknown iPoker XML action type={other} in game {}",
                        game.gamecode
                    )));
                }
            }
        }
    }

    // Reconcile explicit blind/ante XML metadata against actual posted actions (R13-P1-06)
    if game.has_sb && game.has_bb && game.sb > game.bb {
        return Err(QuarantineReason::ParseError(format!(
            "iPoker XML <smallblind> ({}) exceeds <bigblind> ({})",
            game.sb, game.bb
        )));
    }
    if game.has_bb {
        if game.bb <= 0 {
            return Err(QuarantineReason::InvalidBigBlind);
        }
        for &(posted, is_ai) in &bb_posts {
            if posted > game.bb || (!is_ai && posted != game.bb) {
                return Err(QuarantineReason::ParseError(format!(
                    "iPoker XML <bigblind> ({}) contradicts BB post ({posted})",
                    game.bb
                )));
            }
        }
        if sb_posts.iter().any(|&(posted, _)| posted > game.bb) {
            return Err(QuarantineReason::ParseError(format!(
                "iPoker XML <bigblind> ({}) is smaller than SB post",
                game.bb
            )));
        }
    }
    if game.has_sb {
        for &(posted, is_ai) in &sb_posts {
            if posted > game.sb || (!is_ai && posted != game.sb) {
                return Err(QuarantineReason::ParseError(format!(
                    "iPoker XML <smallblind> ({}) contradicts SB post ({posted})",
                    game.sb
                )));
            }
        }
    }
    if game.has_ante {
        if game.ante > 0 && ante_posts.is_empty() {
            return Err(QuarantineReason::ParseError(format!(
                "iPoker XML positive <ante> ({}) has no ante post actions",
                game.ante
            )));
        }
        if game.ante == 0 && !ante_posts.is_empty() {
            return Err(QuarantineReason::ParseError(
                "iPoker XML zero <ante> contradicts posted ante actions".to_string(),
            ));
        }
        for &(posted, is_ai) in &ante_posts {
            if posted > game.ante || (!is_ai && posted != game.ante) {
                return Err(QuarantineReason::ParseError(format!(
                    "iPoker XML <ante> ({}) contradicts ante post ({posted})",
                    game.ante
                )));
            }
        }
    }

    // Reconcile per-player `rakeamount` against game `<rake>` (R13-P1-07 / R14-P1-06)
    let players_with_rake = game.players.iter().filter(|p| p.rakeamount.is_some()).count();
    let _positive_rake_players = game
        .players
        .iter()
        .filter(|p| p.rakeamount.is_some_and(|r| r > 0))
        .count();
    let sum_player_rake_i: i128 = game
        .players
        .iter()
        .filter_map(|p| p.rakeamount)
        .map(i128::from)
        .sum();
    if sum_player_rake_i < 0 || sum_player_rake_i > i64::MAX as i128 {
        return Err(QuarantineReason::ParseError(
            "iPoker XML player rakeamount overflow".to_string(),
        ));
    }
    if players_with_rake > 0 {
        if let Some(explicit_rake) = game.rake {
            if sum_player_rake_i != explicit_rake as i128 {
                return Err(QuarantineReason::ParseError(format!(
                    "iPoker XML player rakeamount sum ({sum_player_rake_i}) contradicts <rake> ({explicit_rake})"
                )));
            }
        } else if sum_player_rake_i > 0
            || (game.players.iter().any(|p| p.win > 0)
                && game
                    .players
                    .iter()
                    .filter(|p| p.win > 0)
                    .all(|p| p.rakeamount == Some(0)))
        {
            game.rake = Some(sum_player_rake_i as Units);
        }
    }

    // Flush any remaining uncalled live bet on the final betting street (excludes PostDead & PostAnte!)
    flush_uncalled(
        current_street,
        &seats,
        &folded,
        &mut street_put,
        &mut stacks,
        &mut uncalled_by_seat,
        &mut uncalled_amt,
        &mut events,
    );

    // Reconcile wins against skins that include uncalled bet inside `win`
    let total_put: Units = put.iter().sum();
    let mut wins: Vec<Units> = game.players.iter().map(|p| p.win.max(0)).collect();
    let mut total_win: Units = wins.iter().sum();
    if total_win > 0 {
        let mut max1: Units = 0;
        let mut max2: Units = 0;
        let mut leader: Option<usize> = None;
        for i in 0..n {
            let net_i = put[i] - uncalled_by_seat[i];
            if net_i > max1 {
                max2 = max1;
                max1 = net_i;
                leader = Some(i);
            } else if net_i > max2 {
                max2 = net_i;
            }
        }
        let excess = max1 - max2;
        let expected_pot = total_put - uncalled_amt - game.rake.unwrap_or(0).max(0);
        if excess > 0 && expected_pot > total_win && (expected_pot - total_win) == excess {
            if let Some(i) = leader {
                if !folded[i] && ante_by_seat[i] >= excess {
                    stacks[i] += excess;
                    uncalled_by_seat[i] += excess;
                    uncalled_amt += excess;
                    let ret_street = events.last().map(|e| e.street).unwrap_or(Street::Preflop);
                    events.push(RawEvent {
                        actor_seat: seats[i].seat_no,
                        street: ret_street,
                        action: ActionKind::UncalledReturn,
                        amount: excess,
                        is_raise_to: false,
                        is_allin_marked: false,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: true,
                    });
                }
            }
        }
    }
    // Reconcile declared player `bet` attributes against action-derived contributions (R13-P1-07).
    // Real iPoker client XML often excludes posted antes from `<player bet="..."/>` both on uncalled
    // preflop steals and on all-ins, so accept both gross-with-ante and live-excluding-ante forms.
    for (i, p) in game.players.iter().enumerate() {
        if let Some(declared_bet) = p.bet {
            let net_put = put[i].saturating_sub(uncalled_by_seat[i]);
            let put_no_ante = put[i].saturating_sub(ante_by_seat[i]);
            let net_no_ante = net_put.saturating_sub(ante_by_seat[i]);
            if declared_bet != put[i]
                && declared_bet != net_put
                && declared_bet != put_no_ante
                && declared_bet != net_no_ante
            {
                return Err(QuarantineReason::ParseError(format!(
                    "iPoker XML player `{}` bet ({declared_bet}) does not match action contributions (put={}, net={net_put})",
                    p.name, put[i]
                )));
            }
        }
    }
    if uncalled_amt > 0 {
        // Explicit rake is already deducted from `win`, so it lowers the expected total.
        let pot_after_uncalled = total_put - uncalled_amt - game.rake.unwrap_or(0).max(0);
        if total_win > pot_after_uncalled {
            let mut over = total_win - pot_after_uncalled;
            for i in 0..n {
                if over <= 0 {
                    break;
                }
                if uncalled_by_seat[i] > 0 && wins[i] > 0 {
                    let d = over.min(uncalled_by_seat[i]).min(wins[i]);
                    wins[i] -= d;
                    total_win -= d;
                    over -= d;
                }
            }
        }
    }

    // Reconcile cash rake if XML omitted explicit <rake> (and downgrade bare `<game>` cash hands
    // without `<session><general>` or tourney player attributes when implicit cash rake is present).
    let mut rake_units = game.rake.unwrap_or(0);
    let net_pot = total_put - uncalled_amt;
    if game.rake.is_none() && net_pot > total_win && total_win > 0 {
        let diff = net_pot - total_win;
        if (diff as i128) * 10 <= net_pot as i128 || diff <= 200 {
            if !has_session_general && is_tournament && !game.has_tourney_player_attrs {
                is_tournament = false;
                currency = cash_fallback_currency;
            }
            if !is_tournament {
                rake_units = diff;
            }
        }
    }

    // Emit Show events for active non-folded players whose cards were revealed at showdown
    let non_folded: usize = (0..n).filter(|&i| seat_active[i] && !folded[i]).count();
    if non_folded >= 2 && boards.lens[0] == 5 {
        for (i, s) in seats.iter_mut().enumerate() {
            if seat_active[i] && !folded[i] && (!s.hole_cards.is_empty() || showed_other.contains(&i)) {
                s.showed_hand = true;
                events.push(RawEvent::simple(s.seat_no, Street::Showdown, ActionKind::Show, 0));
            }
        }
    }

    // Emit Collect events (handles winner-mucks-hand seamlessly!)
    for (i, &w) in wins.iter().enumerate() {
        if w > 0 {
            seat_active[i] = true;
            events.push(RawEvent::simple(
                seats[i].seat_no,
                Street::Showdown,
                ActionKind::Collect,
                w,
            ));
        }
    }

    let seats: Vec<RawSeat> = seats
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| seat_active[i] || put[i] > 0 || wins[i] > 0)
        .map(|(_, mut s)| {
            s.is_sitting_out = false;
            s
        })
        .collect();
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let Some(timestamp_utc) = parse_ipoker_startdate(&game.startdate) else {
        return Err(QuarantineReason::ParseError(format!(
            "ipoker: unreadable startdate '{}'",
            game.startdate
        )));
    };

    let table_max = session.table_size.max(seats.len() as u8);
    let table_name = if !session.table_name.is_empty() {
        session.table_name.clone()
    } else {
        session.tournament_name.clone()
    };

    let format = if is_tournament {
        if session.tournament_name.is_empty() && !has_session_tid {
            GameFormat::Mtt
        } else {
            detect_tournament_format_canonical(
                Room::IPoker,
                &session.tournament_name,
                "",
                seats.iter().any(|s| s.bounty > 0),
                bounty_pool_cents,
            )
        }
    } else {
        GameFormat::Cash
    };

    Ok(RawParsedHand {
        room: Room::IPoker,
        room_hand_id: game.gamecode,
        tournament_id: if is_tournament && has_session_tid {
            Some(session.tournament_code.clone())
        } else {
            None
        },
        table_name,
        game_type,
        format,
        currency,
        table_max,
        button_seat,
        timestamp_utc,
        sb_units: game.sb,
        bb_units: game.bb,
        ante_units,
        straddle_units: 0,
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level: 0,
        rake_units,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(net_pot),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats,
        events,
        boards,
        raw_text: game.raw_snippet,
    })
}

/// Parse an iPoker `<startdate>`: `YYYY-MM-DD HH:MM:SS` (also `/`), `MM-DD-YYYY` / `DD-MM-YYYY`
/// (with `> 12` disambiguation, defaulting to `MM-DD-YYYY`), ISO `YYYY-MM-DDTHH:MM:SS[.fff][Z|+HH:MM]`,
/// or a bare date (`00:00:00 UTC`). Returns `None` when unreadable instead of epoch 0.
fn parse_ipoker_startdate(s: &str) -> Option<i64> {
    let ts = parse_timestamp_utc(s);
    if ts != 0 {
        return Some(ts);
    }
    let s = s.trim();
    let sep_at = s.find(|c: char| c.is_whitespace() || c == 'T');
    let sep_char = sep_at.and_then(|i| s[i..].chars().next());
    let (date, rest) = match (sep_at, sep_char) {
        (Some(i), Some(c)) => (&s[..i], s[i + c.len_utf8()..].trim()),
        _ => (s, ""),
    };
    let (time, offset) = if sep_char == Some('T') {
        let at = rest
            .find(|c: char| matches!(c, 'Z' | '+' | '-'))
            .unwrap_or(rest.len());
        let time = rest[..at].split('.').next().unwrap_or("");
        if rest.contains(char::is_whitespace) || time.is_empty() {
            return None;
        }
        let zone = &rest[at..];
        let offset = match zone {
            "" | "Z" => 0,
            _ => {
                let sign = if zone.starts_with('-') { -1 } else { 1 };
                let digits = zone.get(1..)?.replace(':', "");
                if !(digits.len() == 2 || digits.len() == 4)
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let h: i64 = digits[..2].parse().ok()?;
                let m: i64 = if digits.len() == 4 {
                    digits[2..].parse().ok()?
                } else {
                    0
                };
                if h > 14 || m > 59 {
                    return None;
                }
                sign * (h * 3600 + m * 60)
            }
        };
        (time, offset)
    } else {
        (rest, 0)
    };
    let time = if time.is_empty() { "00:00:00" } else { time };
    let sep = if date.contains('-') { '-' } else { '/' };
    let mut f = date.split(sep);
    let (Some(a), Some(b), Some(c), None) = (f.next(), f.next(), f.next(), f.next()) else {
        return None;
    };
    let ymd = if a.len() == 4 && b.len() == 2 && c.len() == 2 {
        format!("{a}-{b}-{c}")
    } else if a.len() == 2 && b.len() == 2 && c.len() == 4 {
        let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
        let (month, day) = if a > 12 { (b, a) } else { (a, b) };
        format!("{c}-{month:02}-{day:02}")
    } else {
        return None;
    };
    match parse_timestamp_utc(&format!("{ymd} {time}")) {
        0 => None,
        t => Some(t - offset),
    }
}

/// Parse Hold'em Manager 3 (HM3) exported iPoker text hand history (`GAME #<id> Version:...`).
fn parse_hm3_ipoker_text(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let lines: Vec<&str> = raw_hand.lines().map(|l| l.trim_end_matches('\r')).collect();
    let header = lines
        .first()
        .copied()
        .map(str::trim)
        .ok_or_else(|| QuarantineReason::ParseError("hm3-ipoker: empty hand".into()))?;

    let after_hash = header
        .strip_prefix("GAME #")
        .ok_or_else(|| QuarantineReason::ParseError("hm3-ipoker: missing GAME #".into()))?;
    let room_hand_id = after_hash
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned();
    if room_hand_id.is_empty() {
        return Err(QuarantineReason::ParseError("hm3-ipoker: empty hand id".into()));
    }

    let header_lo = header.to_ascii_lowercase();
    let mut is_tournament = header_lo.contains("tournament");
    let game_type = detect_game_type(header);
    let timestamp_utc = parse_timestamp_utc(header);

    let mut table_max: u8 = 0;
    let mut table_name = String::new();
    let mut tournament_id: Option<String> = None;
    let mut buyin_cents: i32 = 0;
    let mut bounty_pool_cents: i32 = 0;
    let mut buyin_currency = Currency::Chips;
    let mut buyin_known = false;
    let mut title_for_format = header.to_owned();
    let mut currency = detect_currency(header, is_tournament);

    let mut seats: Vec<RawSeat> = Vec::new();
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();
    let mut button_seat: u8 = 0;
    let mut body_start = 1usize;

    for (idx, &raw_line) in lines.iter().enumerate().skip(1) {
        let l = raw_line.trim();
        if l.is_empty() {
            continue;
        }
        if let Some(rest) = l.strip_prefix("Table Size ") {
            table_max = rest.trim().parse::<u8>().unwrap_or(0);
            body_start = idx + 1;
            continue;
        }
        if let Some(rest) = l.strip_prefix("Table ") {
            if rest.contains("(Tournament:") {
                is_tournament = true;
                currency = Currency::Chips;
            }
            title_for_format = rest.to_owned();
            if let Some(bi_pos) = rest.find("Buy-In:") {
                let bi_part = rest[bi_pos + 7..].trim().trim_end_matches(')');
                let pb = parse_tournament_buyin_with_context(bi_part, Currency::Chips, false);
                buyin_cents = pb.buyin_cents;
                bounty_pool_cents = pb.bounty_pool_cents;
                buyin_currency = pb.currency;
                buyin_known = pb.known;
                if currency == Currency::Chips || currency == Currency::Usd {
                    currency = detect_currency(bi_part, is_tournament);
                }
            }
            let before_paren = rest.split('(').next().unwrap_or(rest).trim();
            table_name = before_paren.to_owned();
            // Extract tournament id from comma-separated numbers like `Name, 1072823026, 1072184535`
            let comma_parts: Vec<&str> = before_paren.split(',').map(str::trim).collect();
            if is_tournament && comma_parts.len() >= 2 {
                if let Some(tid) = comma_parts.iter().rev().find(|p| p.chars().all(|c| c.is_ascii_digit()) && p.len() >= 5) {
                    tournament_id = Some((*tid).to_owned());
                }
            }
            body_start = idx + 1;
            continue;
        }
        if let Some(rest) = l.strip_prefix("Seat ") {
            if let Some(colon) = rest.find(": ") {
                if let Ok(seat_no) = rest[..colon].trim().parse::<u8>() {
                    let after_colon = &rest[colon + 2..];
                    if let Some(in_chips_pos) = after_colon.rfind(" in chips)") {
                        if let Some(open_p) = after_colon[..in_chips_pos].rfind(" (") {
                            let pname = after_colon[..open_p].trim().to_owned();
                            let stack_str = &after_colon[open_p + 2..in_chips_pos];
                            if let Some(stack_u) = parse_units(stack_str) {
                                let tail = &after_colon[in_chips_pos + " in chips)".len()..];
                                if tail.contains("DEALER") {
                                    button_seat = seat_no;
                                }
                                if currency == Currency::Usd && (stack_str.contains('€') || stack_str.contains('£')) {
                                    currency = detect_currency(stack_str, is_tournament);
                                }
                                let sidx = seats.len();
                                name_to_idx.insert(pname.clone(), sidx);
                                seats.push(RawSeat {
                                    seat_no,
                                    player_name: pname,
                                    starting_stack: stack_u,
                                    bounty: 0,
                                    hole_cards: HoleCards::EMPTY,
                                    is_hero: false,
                                    is_sitting_out: false,
                                    showed_hand: false,
                                    mucked_hand: false,
                                });
                                body_start = idx + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        body_start = idx;
        break;
    }

    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    let n = seats.len();
    let mut rem_stacks: Vec<Units> = seats.iter().map(|s| s.starting_stack.max(0)).collect();
    let mut street_put: Vec<Units> = vec![0; n];
    let mut total_put: Vec<Units> = vec![0; n];
    let mut folded: Vec<bool> = vec![false; n];
    let mut seat_active: Vec<bool> = vec![false; n];
    let mut total_returned: Units = 0;
    let mut total_collected: Units = 0;

    let mut sb_units: Units = 0;
    let mut bb_units: Units = 0;
    let mut ante_units: Units = 0;
    let mut rake_units: Units = 0;
    let mut summary_pot = SummaryPotLine::default();
    let mut summary_monetary_buf = String::new();
    let mut boards = BoardSet::EMPTY;
    let mut street_prog = StreetProgression::default();
    let mut events: Vec<RawEvent> = Vec::new();
    let mut current_street = Street::Preflop;
    let mut in_summary = false;

    let flush_uncalled = |street: Street,
                          seats: &[RawSeat],
                          street_put: &mut [Units],
                          rem_stacks: &mut [Units],
                          total_returned: &mut Units,
                          events: &mut Vec<RawEvent>| {
        if !street.is_betting_street() {
            return;
        }
        let mut max1 = 0;
        let mut max2 = 0;
        let mut leader = None;
        for (i, &b) in street_put.iter().enumerate() {
            if b > max1 {
                max2 = max1;
                max1 = b;
                leader = Some(i);
            } else if b > max2 {
                max2 = b;
            }
        }
        let excess = max1 - max2;
        if excess > 0 {
            if let Some(i) = leader {
                rem_stacks[i] += excess;
                *total_returned += excess;
                street_put[i] -= excess;
                events.push(RawEvent::simple(
                    seats[i].seat_no,
                    street,
                    ActionKind::UncalledReturn,
                    excess,
                ));
            }
        }
    };

    // Build descending-length actor lookup for `<name>: <action>`
    let mut names_desc: Vec<(String, usize)> = seats
        .iter()
        .enumerate()
        .map(|(i, s)| (s.player_name.clone(), i))
        .collect();
    names_desc.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

    for &raw_line in &lines[body_start..] {
        let l = raw_line.trim();
        if l.is_empty() {
            continue;
        }
        if l.starts_with("*** ") {
            if l.starts_with("*** HOLE CARDS ***") {
                street_prog.on_hole_cards()?;
                current_street = Street::Preflop;
            } else if l.starts_with("*** FLOP ***") {
                let hc = HoleCards::parse_tokens(l);
                street_prog.apply_street_board(0, Street::Flop, hc.as_slice(), &mut boards)?;
                flush_uncalled(current_street, &seats, &mut street_put, &mut rem_stacks, &mut total_returned, &mut events);
                street_put.fill(0);
                current_street = Street::Flop;
            } else if l.starts_with("*** TURN ***") {
                let hc = HoleCards::parse_tokens(l);
                street_prog.apply_street_board(0, Street::Turn, hc.as_slice(), &mut boards)?;
                flush_uncalled(current_street, &seats, &mut street_put, &mut rem_stacks, &mut total_returned, &mut events);
                street_put.fill(0);
                current_street = Street::Turn;
            } else if l.starts_with("*** RIVER ***") {
                let hc = HoleCards::parse_tokens(l);
                street_prog.apply_street_board(0, Street::River, hc.as_slice(), &mut boards)?;
                flush_uncalled(current_street, &seats, &mut street_put, &mut rem_stacks, &mut total_returned, &mut events);
                street_put.fill(0);
                current_street = Street::River;
            } else if l.starts_with("*** SUMMARY ***") {
                flush_uncalled(current_street, &seats, &mut street_put, &mut rem_stacks, &mut total_returned, &mut events);
                in_summary = true;
            }
            continue;
        }

        if in_summary {
            if is_summary_monetary_line(l) {
                if !summary_monetary_buf.is_empty() {
                    summary_monetary_buf.push('\n');
                }
                summary_monetary_buf.push_str(l);
                continue;
            }
            if let Some((sidx, act)) = split_hm3_actor(l, &names_desc) {
                if let Some(rest) = strip_action_keyword_ws(act, "wins") {
                    let amt = parse_required_leading_units(rest, "ipoker hm3 wins")?;
                    if amt > 0 {
                        seat_active[sidx] = true;
                    }
                    total_collected = total_collected
                        .checked_add(amt)
                        .ok_or_else(|| QuarantineReason::ParseError("monetary sum overflow".to_string()))?;
                    events.push(RawEvent::simple(
                        seats[sidx].seat_no,
                        Street::Showdown,
                        ActionKind::Collect,
                        amt,
                    ));
                }
            }
            continue;
        }

        if let Some(rest) = l.strip_prefix("Dealt to ") {
            if let Some(open) = rest.rfind(" [") {
                let pname = rest[..open].trim();
                let hc = HoleCards::parse_tokens(&rest[open + 1..]);
                if !hc.is_empty() {
                    if let Some(&sidx) = name_to_idx.get(pname) {
                        seats[sidx].hole_cards = hc;
                        seats[sidx].is_hero = true;
                        seat_active[sidx] = true;
                    }
                }
            }
            continue;
        }

        if let Some((sidx, act)) = split_hm3_actor(l, &names_desc) {
            let sno = seats[sidx].seat_no;
            let prev_ev_len = events.len();
            if let Some(rest) = act.strip_prefix("Post Ante ") {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    if amt > 0 {
                        ante_units = ante_units.max(amt);
                        let add = amt.min(rem_stacks[sidx]);
                        rem_stacks[sidx] -= add;
                        total_put[sidx] += add;
                        events.push(RawEvent {
                            actor_seat: sno,
                            street: Street::Preflop,
                            action: ActionKind::PostAnte,
                            amount: amt,
                            is_raise_to: false,
                            is_allin_marked: rem_stacks[sidx] == 0,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        });
                    }
                }
            } else if let Some(rest) = act.strip_prefix("Post SB ") {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    sb_units = sb_units.max(amt);
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: Street::Preflop,
                        action: ActionKind::PostSb,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: rem_stacks[sidx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
            } else if let Some(rest) = act.strip_prefix("Post BB ") {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    bb_units = bb_units.max(amt);
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: Street::Preflop,
                        action: ActionKind::PostBb,
                        amount: amt,
                        is_raise_to: false,
                        is_allin_marked: rem_stacks[sidx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
            } else if let Some(rest) = act
                .strip_prefix("Post Dead ")
                .or_else(|| act.strip_prefix("Post "))
            {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    total_put[sidx] += add;
                    events.push(RawEvent::simple(sno, Street::Preflop, ActionKind::PostDead, amt));
                }
            } else if act == "Fold" || act.starts_with("Fold ") {
                folded[sidx] = true;
                events.push(RawEvent::simple(sno, current_street, ActionKind::Fold, 0));
            } else if act == "Check" || act.starts_with("Check ") {
                events.push(RawEvent::simple(sno, current_street, ActionKind::Check, 0));
            } else if let Some(rest) = act.strip_prefix("Call ") {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::Call,
                        amount: add,
                        is_raise_to: false,
                        is_allin_marked: rem_stacks[sidx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
            } else if let Some(rest) = act.strip_prefix("Bet ") {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::Bet,
                        amount: add,
                        is_raise_to: false,
                        is_allin_marked: rem_stacks[sidx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
            } else if let Some(rest) = act
                .strip_prefix("Raise (NF) ")
                .or_else(|| act.strip_prefix("Raise "))
            {
                if let Some(to_amt) = rest.split_whitespace().next().and_then(parse_units) {
                    let desired_add = (to_amt - street_put[sidx]).max(0);
                    let add = desired_add.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::Raise,
                        amount: to_amt,
                        is_raise_to: true,
                        is_allin_marked: rem_stacks[sidx] == 0,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
            } else if let Some(rest) = act
                .strip_prefix("Allin ")
                .or_else(|| act.strip_prefix("All-in "))
            {
                if let Some(amt) = rest.split_whitespace().next().and_then(parse_units) {
                    let add = amt.min(rem_stacks[sidx]);
                    rem_stacks[sidx] -= add;
                    street_put[sidx] += add;
                    total_put[sidx] += add;
                    events.push(RawEvent {
                        actor_seat: sno,
                        street: current_street,
                        action: ActionKind::AllIn,
                        amount: add,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                }
            } else if let Some(rest) = act.strip_prefix("Shows ") {
                let hc = HoleCards::parse_tokens(rest);
                if !hc.is_empty() && seats[sidx].hole_cards.is_empty() {
                    seats[sidx].hole_cards = hc;
                }
                seats[sidx].showed_hand = true;
                events.push(RawEvent::simple(sno, Street::Showdown, ActionKind::Show, 0));
            } else if act.starts_with("Mucks") {
                seats[sidx].mucked_hand = true;
                events.push(RawEvent::simple(sno, Street::Showdown, ActionKind::Muck, 0));
            }
            if events.len() > prev_ev_len {
                seat_active[sidx] = true;
            }
        }
    }

    if bb_units <= 0 && sb_units > 0 {
        bb_units = sb_units
            .checked_mul(2)
            .ok_or(QuarantineReason::InvalidBigBlind)?;
    }
    if bb_units <= 0 {
        return Err(QuarantineReason::InvalidBigBlind);
    }

    // Reconcile uncalled included inside `wins` if any
    let sum_put: Units = total_put
        .iter()
        .copied()
        .try_fold(0i64, i64::checked_add)
        .ok_or_else(|| QuarantineReason::ParseError("ipoker: pot overflow".into()))?;
    let net_pot = sum_put - total_returned;
    if total_returned > 0 && total_collected > net_pot && total_collected <= sum_put {
        let excess = total_collected - net_pot;
        if let Some(last_ret_seat) = events
            .iter()
            .rev()
            .find(|e| e.action == ActionKind::UncalledReturn)
            .map(|e| e.actor_seat)
        {
            if let Some(col_ev) = events
                .iter_mut()
                .rev()
                .find(|e| e.action == ActionKind::Collect && e.actor_seat == last_ret_seat && e.amount >= excess)
            {
                col_ev.amount -= excess;
                total_collected -= excess;
            }
        }
    }
    if !summary_monetary_buf.is_empty() {
        let strict = parse_summary_pot_line_strict(&summary_monetary_buf);
        rake_units = strict.rake;
        summary_pot = strict;
    }
    if let Some(err_msg) = summary_pot.first_error() {
        return Err(QuarantineReason::ParseError(err_msg));
    }
    let total_pot_reported = summary_pot.total_pot.as_ref().and_then(|r| r.as_ref().ok().copied());
    if !is_tournament
        && !summary_pot.has_explicit_rake
        && rake_units == 0
        && net_pot > total_collected
        && total_collected > 0
    {
        let diff = net_pot - total_collected;
        if (diff as i128) * 10 <= net_pot as i128 || diff <= 200 {
            rake_units = diff;
        }
    }

    let (exact_layers, collected_by_seat) =
        build_exact_layers_and_collected(&seats, &events, &total_put)?;
    let nlh_ctx = pd_model::pot_layers::compute_nlh_showdown_context(
        game_type,
        &seats,
        &boards,
        boards.lens[1] > 0,
    );
    let format = if is_tournament {
        detect_tournament_format_canonical(
            Room::IPoker,
            &title_for_format,
            "",
            seats.iter().any(|s| s.bounty > 0),
            bounty_pool_cents,
        )
    } else {
        GameFormat::Cash
    };
    validate_reported_pot_and_buckets_with_options(
        &summary_pot,
        &exact_layers,
        &collected_by_seat,
        net_pot,
        rake_units,
        summary_pot.splash_fee,
        summary_pot.jackpot,
        0,
        false,
        boards.lens[1] > 0,
        format.chip_tolerance(bb_units),
        currency == Currency::Chips,
        bb_units,
        &[],
        &[],
        nlh_ctx.as_ref().map(|c| c.ranks.as_slice()),
        nlh_ctx.as_ref(),
        false,
        true,
        false,
    )?;

    let seats: Vec<RawSeat> = seats
        .into_iter()
        .enumerate()
        .filter(|&(i, _)| seat_active[i])
        .map(|(_, mut s)| {
            s.is_sitting_out = false;
            s
        })
        .collect();
    if seats.len() < 2 {
        return Err(QuarantineReason::TooFewSeats);
    }

    Ok(RawParsedHand {
        room: Room::IPoker,
        room_hand_id,
        tournament_id,
        table_name,
        game_type,
        format,
        currency,
        table_max: table_max.max(seats.len() as u8),
        button_seat,
        timestamp_utc,
        sb_units,
        bb_units,
        ante_units,
        straddle_units: 0,
        buyin_cents,
        bounty_pool_cents,
        buyin_currency,
        buyin_known,
        tournament_level: 0,
        rake_units,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported,
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats,
        events,
        boards,
        raw_text: raw_hand.to_owned(),
    })
}

fn split_hm3_actor<'a>(line: &'a str, names_desc: &[(String, usize)]) -> Option<(usize, &'a str)> {
    for (name, idx) in names_desc {
        if let Some(rest) = line.strip_prefix(name.as_str()) {
            if let Some(after) = rest.strip_prefix(": ") {
                return Some((*idx, after.trim()));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twister_recovers_bb_when_bb_shortstack_is_allin_on_ante() {
        let xml = r#"<session sessioncode="9001">
<general><nickname>Hero</nickname><tournamentcode>T1</tournamentcode><tournamentname>Twister 5</tournamentname><gametype>Holdem NL</gametype><buyin>5</buyin><currency>EUR</currency><tablesize>3</tablesize></general>
<game gamecode="99001"><general><startdate>2026-01-01 12:00:00</startdate><players>
<player seat="1" name="Hero" chips="500" dealer="1" win="70" bet="45"/>
<player seat="2" name="SBPlayer" chips="400" dealer="0" win="0" bet="20"/>
<player seat="3" name="BBShort" chips="5" dealer="0" win="0" bet="5"/>
</players></general>
<round no="0"><action no="1" player="SBPlayer" type="15" sum="5"/><action no="2" player="BBShort" type="15" sum="5"/><action no="3" player="Hero" type="15" sum="5"/><action no="4" player="SBPlayer" type="1" sum="15"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HK</cards><cards type="Pocket" player="SBPlayer">C2 D7</cards><cards type="Pocket" player="BBShort">SQ CJ</cards><action no="5" player="Hero" type="23" sum="40"/><action no="6" player="SBPlayer" type="0" sum="0"/></round>
<round no="2"><cards type="Flop">D2 H7 S9</cards></round>
<round no="3"><cards type="Turn">C4</cards></round>
<round no="4"><cards type="River">HT</cards></round>
</game></session>"#;
        let hand = IPokerParser.parse_hand(xml).expect("must recover bb=2*sb for 3-way BB ante-all-in");
        // sb=15 (150_000 internal units), bb=30 (300_000 internal units)
        assert_eq!(hand.sb_units, 150_000);
        assert_eq!(hand.bb_units, 300_000);
        assert_eq!(hand.ante_units, 50_000);
    }

    #[test]
    fn twister_recovers_blinds_from_ante_when_isolated_hu_omits_all_blind_actions() {
        let xml = r#"<session sessioncode="9002">
<general><nickname>Hero</nickname><tournamentcode>T2</tournamentcode><tournamentname>Twister 5</tournamentname><gametype>Holdem NL</gametype><buyin>5</buyin><currency>EUR</currency><tablesize>3</tablesize></general>
<game gamecode="99002"><general><startdate>2026-01-01 12:01:00</startdate><players>
<player seat="1" name="Hero" chips="1495" dealer="1" win="10" bet="5"/>
<player seat="2" name="Shorty" chips="5" dealer="0" win="0" bet="5"/>
</players></general>
<round no="0"><action no="1" player="Hero" type="15" sum="5"/><action no="2" player="Shorty" type="15" sum="5"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HK</cards><cards type="Pocket" player="Shorty">C2 D7</cards></round>
<round no="2"><cards type="Flop">D2 H7 S9</cards></round>
<round no="3"><cards type="Turn">C4</cards></round>
<round no="4"><cards type="River">HT</cards></round>
</game></session>"#;
        let hand = IPokerParser.parse_hand(xml).expect("must recover fallback blinds from ante");
        assert_eq!(hand.ante_units, 50_000);
        assert_eq!(hand.sb_units, 100_000);
        assert_eq!(hand.bb_units, 200_000);
    }

    #[test]
    fn twister_reconciles_uncalled_ante_on_single_winner_hu_allin() {
        let xml = r#"<session sessioncode="8731716756">
<general><nickname>HTNTN</nickname><tournamentcode>1181712005</tournamentcode><tournamentname>Twister €10 SNG</tournamentname><gametype>Holdem NL</gametype><buyin>€0 + €0.70 + €9.30</buyin><totalbuyin>€10</totalbuyin><tournamentcurrency>EUR</tournamentcurrency><currency>USD</currency><tablesize>3</tablesize></general>
<game gamecode="12584660214"><general><startdate>10-18-2026 17:39:06</startdate>
<players>
<player seat="10" name="Vigilantpoker86" chips="1,492" dealer="0" win="16" bet="10"/>
<player seat="6" name="HTNTN" chips="8" dealer="1" win="0" bet="8"/>
</players><smallblind>50</smallblind><bigblind>100</bigblind></general>
<round no="0"><action no="1" player="HTNTN" type="15" sum="8"/><action no="2" player="Vigilantpoker86" type="15" sum="10"/></round>
<round no="1"><cards type="Pocket" player="Vigilantpoker86">H6 CA</cards><cards type="Pocket" player="HTNTN">H9 C7</cards></round>
<round no="2"><cards type="Flop">S6 C8 H8</cards></round>
<round no="3"><cards type="Turn">D6</cards></round>
<round no="4"><cards type="River">S4</cards></round>
</game></session>"#;
        let raw = IPokerParser.parse_hand(xml).expect("parse HU single-winner ante all-in");
        assert_eq!(raw.ante_units, 100_000);
        let ch = pd_model::canonicalize_and_verify(raw, 1, 1).expect("zero chip imbalance");
        assert_eq!(ch.accounting.imbalance_units, 0);
        let winner = ch.players.iter().find(|p| p.player_name == "Vigilantpoker86").unwrap();
        let loser = ch.players.iter().find(|p| p.player_name == "HTNTN").unwrap();
        assert_eq!(winner.total_returned, 20_000);
        assert_eq!(winner.rec.net_units, 80_000);
        assert_eq!(loser.rec.net_units, -80_000);
    }

    #[test]
    fn twister_reconciles_uncalled_ante_on_chopped_hu_allin() {
        let xml = r#"<session sessioncode="8730404818">
<general><nickname>HTNTN</nickname><tournamentcode>1181478106</tournamentcode><tournamentname>Twister €10 SNG</tournamentname><gametype>Holdem NL</gametype><buyin>€0 + €0.70 + €9.30</buyin><totalbuyin>€10</totalbuyin><tournamentcurrency>EUR</tournamentcurrency><currency>USD</currency><tablesize>3</tablesize></general>
<game gamecode="12579982522"><general><startdate>10-16-2026 17:16:21</startdate>
<players>
<player seat="6" name="HTNTN" chips="1,499" dealer="0" win="1" bet="5"/>
<player seat="3" name="whoXwho" chips="1" dealer="1" win="1" bet="1"/>
</players><smallblind>30</smallblind><bigblind>60</bigblind></general>
<round no="0"><action no="1" player="whoXwho" type="15" sum="1"/><action no="2" player="HTNTN" type="15" sum="5"/></round>
<round no="1"><cards type="Pocket" player="HTNTN">C7 C5</cards><cards type="Pocket" player="whoXwho">H6 D7</cards></round>
<round no="2"><cards type="Flop">DQ D2 S9</cards></round>
<round no="3"><cards type="Turn">H7</cards></round>
<round no="4"><cards type="River">SJ</cards></round>
</game></session>"#;
        let raw = IPokerParser.parse_hand(xml).expect("parse HU chopped ante all-in");
        assert_eq!(raw.ante_units, 50_000);
        let ch = pd_model::canonicalize_and_verify(raw, 2, 1).expect("zero chip imbalance");
        assert_eq!(ch.accounting.imbalance_units, 0);
        let p_big = ch.players.iter().find(|p| p.player_name == "HTNTN").unwrap();
        let p_short = ch.players.iter().find(|p| p.player_name == "whoXwho").unwrap();
        assert_eq!(p_big.total_returned, 40_000);
        assert_eq!(p_big.rec.net_units, 0);
        assert_eq!(p_short.rec.net_units, 0);
    }

    #[test]
    fn ipoker_xml_preserves_session_general_in_raw_text_and_roundtrips() {
        let xml = r#"<root>
<general>
  <client_version>25.1.1.9</client_version>
  <mode>real</mode>
  <gametype>Holdem NL</gametype>
  <tablename>BHS|€45,000 GTD ELIMINATOR, 1142047897</tablename>
  <tournamentcurrency>EUR</tournamentcurrency>
  <currency>USD</currency>
  <nickname>HeroNick</nickname>
  <tablesize>8</tablesize>
  <tournamentcode>1140953414</tournamentcode>
  <tournamentname>BHS|€45,000 GTD ELIMINATOR</tournamentname>
  <buyin>€22.75 + €22.75 + €4.50</buyin>
  <totalbuyin>€50</totalbuyin>
</general>
<game gamecode="11809192337">
  <general>
    <startdate>2025-11-01 21:40:01</startdate>
    <smallblind>300</smallblind>
    <bigblind>600</bigblind>
    <ante>90</ante>
    <players>
      <player seat="1" name="HeroNick" chips="95,470" dealer="1" rebuy="0" addon="0" win="990" bet="1,290" reg_code="881"/>
      <player seat="3" name="OppSB" chips="103,180" dealer="0" rebuy="0" addon="0" win="0" bet="390" reg_code=""/>
      <player seat="5" name="OppBB" chips="88,000" dealer="0" rebuy="0" addon="0" win="0" bet="690" reg_code=""/>
    </players>
  </general>
  <round no="0"><action no="1" player="OppSB" sum="90" type="15"/><action no="2" player="OppBB" sum="90" type="15"/><action no="3" player="HeroNick" sum="90" type="15"/><action no="4" player="OppSB" sum="300" type="1"/><action no="5" player="OppBB" sum="600" type="2"/></round>
  <round no="1"><cards type="Pocket" player="HeroNick">SA DK</cards><action no="6" player="HeroNick" sum="1,200" type="23"/><action no="7" player="OppSB" sum="0" type="0"/><action no="8" player="OppBB" sum="0" type="0"/></round>
</game>
</root>"#;
        let parsed1 = IPokerParser.parse_hand(xml).expect("parse MTT PKO <root>");
        assert_eq!(parsed1.format, GameFormat::Pko);
        assert_eq!(parsed1.tournament_id.as_deref(), Some("1140953414"));
        assert!(parsed1.raw_text.contains("<tournamentcode>1140953414</tournamentcode>"));
        assert!(parsed1.raw_text.contains("<tournamentname>BHS|€45,000 GTD ELIMINATOR</tournamentname>"));
        assert!(parsed1.raw_text.contains("<buyin>€22.75 + €22.75 + €4.50</buyin>"));
        assert!(parsed1.raw_text.contains("<game gamecode=\"11809192337\">"));
        assert!(parsed1.raw_text.starts_with("<root>"));
        assert!(parsed1.raw_text.ends_with("</root>"));

        // Re-importing stored raw_text must preserve 1:1 tournament metadata & format
        let parsed2 = IPokerParser.parse_hand(&parsed1.raw_text).expect("roundtrip stored raw_text");
        assert_eq!(parsed2.format, parsed1.format);
        assert_eq!(parsed2.tournament_id, parsed1.tournament_id);
        assert_eq!(parsed2.buyin_cents, parsed1.buyin_cents);
        assert_eq!(parsed2.bounty_pool_cents, parsed1.bounty_pool_cents);
        assert_eq!(parsed2.buyin_currency, parsed1.buyin_currency);
        assert_eq!(parsed2.table_name, parsed1.table_name);
        assert_eq!(parsed2.table_max, parsed1.table_max);
        assert_eq!(parsed2.game_type, parsed1.game_type);
        assert_eq!(parsed2.currency, parsed1.currency);
        assert_eq!(parsed2.room_hand_id, parsed1.room_hand_id);
        assert_eq!(
            parsed2.seats.iter().find(|s| s.player_name == "HeroNick").unwrap().is_hero,
            true
        );

        // Cash XML wrapped in <session> with empty <tournamentcode> stays Cash
        let cash_xml = r#"<session sessioncode="55"><general><nickname>Hero</nickname><gametype>Holdem NL</gametype><currency>EUR</currency><tablename>CashTbl</tablename><tablesize>6</tablesize></general>
<game gamecode="5501"><general><startdate>2026-05-01 12:00:00</startdate><smallblind>1</smallblind><bigblind>2</bigblind><rake>0</rake><players>
<player seat="1" name="Hero" chips="200" dealer="1" win="0" bet="1"/>
<player seat="2" name="V1" chips="200" dealer="0" win="3" bet="2"/>
</players></general>
<round no="0"><action no="1" player="Hero" type="1" sum="1"/><action no="2" player="V1" type="2" sum="2"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HK</cards><action no="3" player="Hero" type="0" sum="0"/></round>
</game></session>"#;
        let cash = IPokerParser.parse_hand(cash_xml).expect("cash with <session>");
        assert_eq!(cash.format, GameFormat::Cash);
        assert_eq!(cash.currency, Currency::Eur);
        assert_eq!(cash.tournament_id, None);
        assert!(cash.raw_text.contains("<tablename>CashTbl</tablename>"));
    }

    #[test]
    fn ipoker_xml_bare_game_without_session_detects_mtt_vs_cash() {
        let bare_mtt = r#"<game gamecode="12695628455">
  <general>
   <startdate>2026-12-08 21:28:07</startdate>
   <smallblind>3,000</smallblind>
   <bigblind>6,000</bigblind>
   <ante>600</ante>
   <players>
    <player addon="0" bet="3,600" chips="97,600" dealer="1" name="SBPlayer" rebuy="0" reg_code="876" seat="1" win="0"/>
    <player addon="0" bet="6,600" chips="132,895" dealer="0" name="BBPlayer" rebuy="0" reg_code="" seat="2" win="10,200"/>
   </players>
  </general>
  <round no="0"><action no="1" player="SBPlayer" sum="600" type="15"/><action no="2" player="BBPlayer" sum="600" type="15"/><action no="3" player="SBPlayer" sum="3,000" type="1"/><action no="4" player="BBPlayer" sum="6,000" type="2"/></round>
  <round no="1"><cards type="Pocket" player="SBPlayer">H10 C7</cards><action no="5" player="SBPlayer" sum="0" type="0"/></round>
</game>"#;
        let mtt = IPokerParser.parse_hand(bare_mtt).expect("bare MTT <game>");
        assert_eq!(mtt.format, GameFormat::Mtt);
        assert_eq!(mtt.currency, Currency::Chips);
        assert_eq!(mtt.tournament_id, None);
        assert!(!mtt.buyin_known);

        // Stream-wrapped synthetic `<session>` without `<general>` (as produced by `split_ipoker_xml_stream`)
        let wrapped_bare_mtt = format!("<session>\n{bare_mtt}\n</session>");
        let wrapped_mtt = IPokerParser.parse_hand(&wrapped_bare_mtt).expect("synthetic wrapped bare MTT");
        assert_eq!(wrapped_mtt.format, GameFormat::Mtt);
        assert_eq!(wrapped_mtt.currency, Currency::Chips);
        assert_eq!(wrapped_mtt.tournament_id, None);

        let bare_cash_sym = r#"<game gamecode="11174811552">
  <general>
   <startdate>2024-12-30 22:46:52</startdate>
   <players>
    <player win="€0.38" seat="3" name="P1" rakeamount="€0.02" chips="€10" bet="€0.20" dealer="0"/>
    <player win="€0" seat="8" name="P2" chips="€10" bet="€0.20" dealer="1"/>
   </players>
  </general>
  <round no="0"><action no="1" player="P2" sum="€0.05" type="1"/><action no="2" player="P1" sum="€0.10" type="2"/></round>
  <round no="1"><action no="3" player="P2" sum="€0.20" type="23"/><action no="4" player="P1" sum="€0.10" type="3"/></round>
  <round no="2"><cards type="Flop">C2 D7 H9</cards><action no="5" player="P1" sum="0" type="4"/><action no="6" player="P2" sum="0" type="4"/></round>
  <round no="3"><cards type="Turn">CJ</cards><action no="7" player="P1" sum="0" type="4"/><action no="8" player="P2" sum="0" type="4"/></round>
  <round no="4"><cards type="River">S4</cards><action no="9" player="P1" sum="0" type="4"/><action no="10" player="P2" sum="0" type="4"/></round>
</game>"#;
        let cash = IPokerParser.parse_hand(bare_cash_sym).expect("bare Cash <game>");
        assert_eq!(cash.format, GameFormat::Cash);
        assert_eq!(cash.currency, Currency::Eur);

        let wrapped_bare_cash = format!("<session>\n{bare_cash_sym}\n</session>");
        let wrapped_cash = IPokerParser.parse_hand(&wrapped_bare_cash).expect("synthetic wrapped bare Cash");
        assert_eq!(wrapped_cash.format, GameFormat::Cash);
        assert_eq!(wrapped_cash.currency, Currency::Eur);
    }

    #[test]
    fn v5092_bare_xml_cash_ante_and_currency_fallback() {
        // 1. Bare `<game>` NL1000 Cash (5/10, ante 1, implicit rake, no currency symbols & no `<session>`):
        //    Previously misclassified as MTT (`ante > 0 && bb >= 100_000`) -> quarantined for rake mismatch!
        let bare_cash_ante_nl1000 = r#"<game gamecode="998877661">
  <general>
    <startdate>2026-06-01 12:00:00</startdate>
    <smallblind>5</smallblind>
    <bigblind>10</bigblind>
    <ante>1</ante>
    <players>
      <player seat="1" name="Hero" chips="1000" dealer="1" bet="21" win="40"/>
      <player seat="2" name="Opp" chips="1000" dealer="0" bet="21" win="0"/>
    </players>
  </general>
  <round no="0"><action no="1" player="Hero" type="15" sum="1"/><action no="2" player="Opp" type="15" sum="1"/><action no="3" player="Hero" type="1" sum="5"/><action no="4" player="Opp" type="2" sum="10"/></round>
  <round no="1"><cards type="Pocket" player="Hero">SA SK</cards><cards type="Pocket" player="Opp">HK DQ</cards><action no="5" player="Hero" type="23" sum="20"/><action no="6" player="Opp" type="3" sum="10"/></round>
  <round no="2"><cards type="Flop">C2 D7 H9</cards><action no="7" player="Opp" type="4" sum="0"/><action no="8" player="Hero" type="4" sum="0"/></round>
  <round no="3"><cards type="Turn">CJ</cards><action no="9" player="Opp" type="4" sum="0"/><action no="10" player="Hero" type="4" sum="0"/></round>
  <round no="4"><cards type="River">S4</cards><action no="11" player="Opp" type="4" sum="0"/><action no="12" player="Hero" type="4" sum="0"/></round>
</game>"#;
        let parsed = IPokerParser
            .parse_hand(bare_cash_ante_nl1000)
            .expect("bare NL1000 ante Cash with implicit rake must parse cleanly");
        assert_eq!(parsed.format, GameFormat::Cash);
        assert_eq!(parsed.rake_units, 20_000);
        pd_model::canonicalize_and_verify(parsed, 1, 1)
            .expect("canonicalize bare NL1000 Cash with implicit rake must succeed");

        // 2. Bare `<game>` Cash where `$` only appears in `<action sum="$...">` must detect `Currency::Usd`
        let bare_cash_usd_action = r#"<game gamecode="998877662">
  <general>
    <startdate>2026-06-01 12:05:00</startdate>
    <smallblind>1</smallblind>
    <bigblind>2</bigblind>
    <players>
      <player seat="1" name="Hero" chips="200" dealer="1" bet="2" win="4"/>
      <player seat="2" name="Opp" chips="200" dealer="0" bet="2" win="0"/>
    </players>
  </general>
  <round no="0"><action no="1" player="Hero" type="1" sum="$1"/><action no="2" player="Opp" type="2" sum="$2"/></round>
  <round no="1"><cards type="Pocket" player="Hero">SA SK</cards><cards type="Pocket" player="Opp">H2 D3</cards><action no="3" player="Hero" type="3" sum="$1"/><action no="4" player="Opp" type="4" sum="0"/></round>
  <round no="2"><cards type="Flop">C2 D7 H9</cards><action no="5" player="Opp" type="4" sum="0"/><action no="6" player="Hero" type="4" sum="0"/></round>
  <round no="3"><cards type="Turn">CJ</cards><action no="7" player="Opp" type="4" sum="0"/><action no="8" player="Hero" type="4" sum="0"/></round>
  <round no="4"><cards type="River">S4</cards><action no="9" player="Opp" type="4" sum="0"/><action no="10" player="Hero" type="4" sum="0"/></round>
</game>"#;
        let usd = IPokerParser
            .parse_hand(bare_cash_usd_action)
            .expect("bare USD action Cash must parse");
        assert_eq!(usd.format, GameFormat::Cash);
        assert_eq!(usd.currency, Currency::Usd);
    }
}
