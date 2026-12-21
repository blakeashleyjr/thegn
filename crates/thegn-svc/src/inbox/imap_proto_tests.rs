use super::*;

fn one(wire: &[u8]) -> Response {
    let (response, used) = parse_response(wire).expect("parses").expect("complete");
    assert_eq!(used, wire.len(), "consumed the whole response");
    response
}

#[test]
fn reader_splits_tagged_untagged_and_continuation_lines() {
    let wire = b"* OK ready\r\nA1 OK done\r\n+ go\r\n";
    let (first, used) = parse_response(wire).unwrap().unwrap();
    assert_eq!(first.tag, Tag::Untagged);
    assert_eq!(first.body, b"OK ready");
    let (second, used2) = parse_response(&wire[used..]).unwrap().unwrap();
    assert_eq!(second.tag, Tag::Tagged("A1".into()));
    assert_eq!(status(&second).unwrap().kind, StatusKind::Ok);
    let (third, _) = parse_response(&wire[used + used2..]).unwrap().unwrap();
    assert_eq!(third.tag, Tag::Continuation);
    assert_eq!(status(&third), None);
}

#[test]
fn continuation_with_literal_shaped_text_is_complete_at_crlf() {
    let (response, used) = parse_response(b"+ Ready for literal {10}\r\n")
        .unwrap()
        .unwrap();
    assert_eq!(response.tag, Tag::Continuation);
    assert_eq!(response.body, b"Ready for literal {10}");
    assert_eq!(used, b"+ Ready for literal {10}\r\n".len());
}

/// A status response's text is plain text (RFC 3501 `resp-text`), so braces
/// at its end announce nothing: waiting for a literal would stall the command
/// until its deadline, or swallow the bytes of the next response.
#[test]
fn status_text_ending_in_braces_is_complete_at_crlf() {
    let untagged = b"* OK [ALERT] quota {3}\r\n";
    let (response, used) = parse_response(untagged).unwrap().unwrap();
    assert_eq!(used, untagged.len());
    assert_eq!(response.tag, Tag::Untagged);
    assert_eq!(response.body, b"OK [ALERT] quota {3}");

    let wire = b"A7 no [LIMIT] over {3}\r\n* 1 EXISTS\r\n";
    let (response, used) = parse_response(wire).unwrap().unwrap();
    assert_eq!(used, b"A7 no [LIMIT] over {3}\r\n".len());
    assert_eq!(response.tag, Tag::Tagged("A7".into()));
    assert_eq!(status(&response).unwrap().kind, StatusKind::No);
    for wire in [
        b"* BYE closing {1}\r\n".as_slice(),
        b"* BAD {2}\r\n",
        b"* PREAUTH hello {0}\r\n",
    ] {
        let (_, used) = parse_response(wire).unwrap().unwrap();
        assert_eq!(used, wire.len());
    }

    // Data responses still announce literals.
    assert_eq!(parse_response(b"* 1 FETCH (BODY[] {3}\r\n"), Ok(None));
    assert_eq!(parse_response(b"* LIST () \"/\" {2}\r\n"), Ok(None));
}

#[test]
fn reader_waits_for_a_whole_line_and_a_whole_literal() {
    assert_eq!(parse_response(b"* OK rea").unwrap(), None);
    assert_eq!(
        parse_response(b"* 1 FETCH (BODY[] {10}\r\nhello").unwrap(),
        None,
        "literal not complete yet"
    );
    assert_eq!(
        parse_response(b"* 1 FETCH (BODY[] {5}\r\nhello").unwrap(),
        None,
        "the line after the literal is not complete yet"
    );
}

#[test]
fn literals_may_hold_crlf_and_braces() {
    let wire = b"* 1 FETCH (UID 7 BODY[HEADER.FIELDS (SUBJECT)] {15}\r\nSubject: a}\r\n\r\n)\r\n";
    let response = one(wire);
    let parsed = fetch(&response).unwrap().unwrap();
    assert_eq!(parsed.uid, Some(7));
    assert_eq!(parsed.header.as_deref(), Some(&b"Subject: a}\r\n\r\n"[..]));
}

#[test]
fn oversize_literal_is_a_body_limit_before_it_is_buffered() {
    let wire = format!("* 1 FETCH (BODY[] {{{}}}\r\n", MAX_LITERAL + 1);
    assert_eq!(
        parse_response(wire.as_bytes()),
        Err(ProtoError::BodyLimit("literal"))
    );
    assert_eq!(
        parse_response(b"* 1 FETCH (BODY[] {99999999999999999999}\r\n"),
        Err(ProtoError::BodyLimit("literal"))
    );
    // At the cap is fine (just incomplete).
    let wire = format!("* 1 FETCH (BODY[] {{{MAX_LITERAL}}}\r\n");
    assert_eq!(parse_response(wire.as_bytes()), Ok(None));
}

#[test]
fn oversize_line_is_a_body_limit_even_without_a_crlf() {
    let long = vec![b'a'; MAX_LINE + 1];
    assert_eq!(parse_response(&long), Err(ProtoError::BodyLimit("line")));
    let mut line = b"* OK ".to_vec();
    line.extend(vec![b'a'; MAX_LINE]);
    line.extend_from_slice(b"\r\n");
    assert_eq!(parse_response(&line), Err(ProtoError::BodyLimit("line")));
}

#[test]
fn many_literals_hit_the_response_cap() {
    let mut wire = Vec::new();
    let chunk = vec![b'x'; MAX_LITERAL];
    while wire.len() <= MAX_RESPONSE {
        wire.extend_from_slice(format!("x {{{MAX_LITERAL}}}\r\n").as_bytes());
        wire.extend_from_slice(&chunk);
    }
    let mut response = b"* 1 FETCH (".to_vec();
    response.extend(wire);
    assert_eq!(
        parse_response(&response),
        Err(ProtoError::BodyLimit("response"))
    );
}

#[test]
fn lexer_rejects_hostile_nesting_and_garbage() {
    let deep = format!(
        "1 FETCH {}{}",
        "(".repeat(MAX_DEPTH + 2),
        ")".repeat(MAX_DEPTH + 2)
    );
    assert!(parse_values(deep.as_bytes()).is_err());
    assert!(parse_values(b"1 FETCH (UID 1").is_err());
    assert!(parse_values(b"1 FETCH (UID 1))").is_err());
    assert!(parse_values(b"\"unterminated").is_err());
    assert!(parse_values(b"{5}\r\nab").is_err(), "truncated literal");
}

#[test]
fn search_and_uidvalidity_and_capability() {
    let r = one(b"* SEARCH 4 9 12\r\n");
    assert_eq!(search(&r).unwrap().unwrap(), vec![4, 9, 12]);
    assert_eq!(
        search(&one(b"* SEARCH\r\n")).unwrap().unwrap(),
        Vec::<u32>::new()
    );
    assert!(search(&one(b"* SEARCH 4 x\r\n")).unwrap().is_err());
    assert!(search(&one(b"* SEARCH 0\r\n")).unwrap().is_err());
    assert!(search(&one(b"* OK fine\r\n")).is_none());

    assert_eq!(
        uidvalidity(&one(b"* OK [UIDVALIDITY 3857529045] UIDs valid\r\n")),
        Some(3_857_529_045)
    );
    assert_eq!(uidvalidity(&one(b"* OK [UIDNEXT 4] next\r\n")), None);
    assert_eq!(uidvalidity(&one(b"A1 OK [UIDVALIDITY 5] tagged\r\n")), None);

    let caps = capabilities(&one(b"* CAPABILITY IMAP4rev1 SASL-IR auth=plain\r\n")).unwrap();
    assert_eq!(caps, ["IMAP4REV1", "SASL-IR", "AUTH=PLAIN"]);
    let caps = capabilities(&one(b"* OK [CAPABILITY IMAP4rev1 LOGINDISABLED] hi\r\n")).unwrap();
    assert!(caps.contains(&"LOGINDISABLED".to_owned()));
}

#[test]
fn fetch_parses_uid_flags_internaldate_and_header() {
    let header = "From: Ann <ann@example.com>\r\nSubject: Hi\r\n\r\n";
    let wire = format!(
        "* 3 FETCH (UID 42 FLAGS (\\Seen $Label) INTERNALDATE \" 7-Jul-1996 02:44:25 -0700\" \
         BODY[HEADER.FIELDS (FROM SUBJECT MESSAGE-ID)] {{{}}}\r\n{header})\r\n",
        header.len()
    );
    let parsed = fetch(&one(wire.as_bytes())).unwrap().unwrap();
    assert_eq!(parsed.seq, 3);
    assert_eq!(parsed.uid, Some(42));
    assert_eq!(parsed.flags, ["\\Seen", "$Label"]);
    // 1996-07-07T09:44:25Z
    assert_eq!(parsed.internal_date, Some(836_732_665));
    assert_eq!(parsed.header.as_deref(), Some(header.as_bytes()));

    // A flag-only unsolicited FETCH has no header.
    let parsed = fetch(&one(b"* 4 FETCH (FLAGS (\\Seen))\r\n"))
        .unwrap()
        .unwrap();
    assert_eq!((parsed.uid, parsed.header), (None, None));
    assert!(fetch(&one(b"* 4 FETCH (UID)\r\n")).unwrap().is_err());
    assert!(fetch(&one(b"* 4 EXISTS\r\n")).is_none());
}

#[test]
fn fetch_parses_a_partial_header_reply() {
    let header = "From: a@x.org\r\nSubject: cut he";
    let wire = format!(
        "* 2 FETCH (UID 8 BODY[HEADER.FIELDS (FROM SUBJECT MESSAGE-ID)]<0> {{{}}}\r\n{header})\r\n",
        header.len()
    );
    let parsed = fetch(&one(wire.as_bytes())).unwrap().unwrap();
    assert_eq!(parsed.uid, Some(8));
    let headers = parse_headers(parsed.header.as_deref().unwrap());
    assert_eq!(headers.from.as_deref(), Some("a@x.org"));
    assert_eq!(headers.subject.as_deref(), Some("cut he"));
}

#[test]
fn message_id_cut_by_a_partial_header_is_unavailable() {
    let cut = parse_headers(b"Subject: long\r\nMessage-ID: <abcdef");
    assert_eq!(cut.message_id, None);
    let complete = parse_headers(b"Subject: long\r\nMessage-ID: <abcdef@example.org>\r\n\r\n");
    assert_eq!(complete.message_id.as_deref(), Some("abcdef@example.org"));
}

#[test]
fn internal_date_rejects_junk() {
    assert_eq!(
        parse_internal_date("17-Jul-1996 02:44:25 +0000"),
        Some(837_571_465)
    );
    for junk in [
        "",
        "17-Foo-1996 02:44:25 +0000",
        "31-Feb-1996 02:44:25 +0000",
        "17-Jul-1996 02:44:25 0700",
    ] {
        assert_eq!(parse_internal_date(junk), None, "{junk}");
    }
}

#[test]
fn headers_unfold_and_keep_the_first_field() {
    let raw = b"Subject: a long\r\n  folded subject\r\nFROM: \"Doe, Jane\"\r\n\t<jane@example.com>\r\nSubject: second\r\nMessage-ID: <abc@host>\r\n\r\nX-After: ignored\r\n";
    let h = parse_headers(raw);
    assert_eq!(h.subject.as_deref(), Some("a long  folded subject"));
    assert_eq!(h.from.as_deref(), Some("\"Doe, Jane\"\t<jane@example.com>"));
    assert_eq!(h.message_id.as_deref(), Some("abc@host"));
    assert_eq!(sender_display(h.from.as_deref().unwrap()), "Doe, Jane");
}

#[test]
fn encoded_words_b_q_and_mixed() {
    assert_eq!(decode_words("=?UTF-8?B?w6l0w6k=?="), "été");
    assert_eq!(
        decode_words("=?utf-8?q?caf=C3=A9_au_lait?="),
        "café au lait"
    );
    assert_eq!(decode_words("=?ISO-8859-1?Q?caf=E9?="), "café");
    assert_eq!(decode_words("=?us-ascii?Q?plain?="), "plain");
    // Whitespace between adjacent encoded words is dropped; elsewhere kept.
    assert_eq!(
        decode_words("Re: =?UTF-8?B?w6k=?= =?UTF-8?Q?t=C3=A9?= done"),
        "Re: été done"
    );
    // Unpadded base64 still decodes.
    assert_eq!(decode_words("=?UTF-8?B?w6l0w6k?="), "été");
    // Unknown charset, bad encoding, bad bytes: left raw.
    assert_eq!(decode_words("=?koi8-r?B?w6k=?="), "=?koi8-r?B?w6k=?=");
    assert_eq!(decode_words("=?UTF-8?X?abc?="), "=?UTF-8?X?abc?=");
    assert_eq!(decode_words("=?us-ascii?Q?=E9?="), "=?us-ascii?Q?=E9?=");
    assert_eq!(decode_words("=?UTF-8?Q?bad=Z?="), "=?UTF-8?Q?bad=Z?=");
    assert_eq!(decode_words("no words"), "no words");
}

#[test]
fn sender_display_prefers_the_name_then_the_address() {
    assert_eq!(sender_display("=?UTF-8?Q?Ren=C3=A9e?= <r@x.org>"), "Renée");
    assert_eq!(sender_display("\"=?UTF-8?B?w6l0w6k=?=\" <e@x.org>"), "été");
    assert_eq!(sender_display("<only@x.org>"), "only@x.org");
    assert_eq!(sender_display("bare@x.org (Comment)"), "bare@x.org");
    assert_eq!(sender_display("\"Q \\\"T\\\"\" <q@x.org>"), "Q \"T\"");
}

#[test]
fn sender_display_shows_only_the_first_of_several_mailboxes() {
    assert_eq!(sender_display("a <a@x>, b <b@y>"), "a");
    assert_eq!(sender_display("<a@x>, b <b@y>"), "a@x");
    assert_eq!(sender_display("a@x, b@y"), "a@x");
    assert_eq!(sender_display("a@x (A, Team), b <b@y>"), "a@x");
    // A comma inside a quoted name is part of the name.
    assert_eq!(sender_display("\"Doe, Jane\" <j@x>, b <b@y>"), "Doe, Jane");
    assert_eq!(sender_display("\"x\\\", y\" <j@x>, b <b@y>"), "x\", y");
}

#[test]
fn sender_display_ignores_comments_when_finding_name_or_address() {
    assert_eq!(sender_display("(Ops, Team) a@x, b@y"), "a@x");
    assert_eq!(sender_display("a@x (alias <z@y>), b@y"), "a@x");
}

#[test]
fn quoting_refuses_crlf_and_nul_and_escapes() {
    assert_eq!(quote("a\"b\\c").unwrap(), "\"a\\\"b\\\\c\"");
    for bad in ["a\r\nA2 STORE 1 +FLAGS (\\Deleted)", "a\nb", "a\rb", "a\0b"] {
        assert_eq!(quote(bad).err(), Some(ProtoError::Unquotable), "{bad:?}");
        assert!(cmd_login("A1", "u", bad).is_err());
        assert!(cmd_login("A1", bad, "p").is_err());
        assert!(cmd_authenticate_plain("A1", "u", bad).is_err());
        assert!(cmd_examine("A1", bad).is_err());
    }
}

#[test]
fn eight_bit_values_are_never_sent_in_a_quoted_string() {
    // IMAP4rev1 quoted strings are 7-bit.
    assert_eq!(quote("pässword").err(), Some(ProtoError::Unquotable));

    // An all-ASCII LOGIN is one quoted line.
    let parts = cmd_login("A2", "me", "pw").unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].as_slice(), b"A2 LOGIN \"me\" \"pw\"\r\n");

    // A non-ASCII password goes as a synchronizing literal.
    let parts = cmd_login("A2", "me", "pässwörd").unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].as_slice(), b"A2 LOGIN \"me\" {10}\r\n");
    assert_eq!(parts[1].as_slice(), "pässwörd\r\n".as_bytes());

    // So does a non-ASCII user name, and both at once.
    let parts = cmd_login("A2", "jöe", "pässwörd").unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0].as_slice(), b"A2 LOGIN {4}\r\n");
    assert_eq!(parts[1].as_slice(), "jöe {10}\r\n".as_bytes());
    assert_eq!(parts[2].as_slice(), "pässwörd\r\n".as_bytes());
    assert!(cmd_login("A2", "jöe", "p\0").is_err());
}

#[test]
fn non_ascii_mailbox_names_are_modified_utf7() {
    assert_eq!(mailbox_name("INBOX"), "INBOX");
    // A name already written in modified UTF-7 is left alone.
    assert_eq!(mailbox_name("Entw&APw-rfe"), "Entw&APw-rfe");
    assert_eq!(mailbox_name("Entwürfe"), "Entw&APw-rfe");
    // RFC 3501 5.1.3's example.
    assert_eq!(
        mailbox_name("~peter/mail/台北/日本語"),
        "~peter/mail/&U,BTFw-/&ZeVnLIqe-"
    );
    assert_eq!(mailbox_name("A&B é"), "A&-B &AOk-");
    // Outside the BMP: a surrogate pair in one run.
    assert_eq!(mailbox_name("😀"), "&2D3eAA-");
    assert_eq!(
        cmd_examine("A3", "Entwürfe").unwrap().as_slice(),
        b"A3 EXAMINE \"Entw&APw-rfe\"\r\n"
    );
    assert!(cmd_examine("A3", "é\r\nA4 DELETE x").is_err());
}

#[test]
fn builders_emit_only_read_only_commands() {
    let since = chrono::NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
    let all = [
        cmd_capability("A1").to_vec(),
        cmd_login("A2", "me", "pw").unwrap()[0].to_vec(),
        cmd_authenticate_plain("A2", "me", "pw").unwrap().to_vec(),
        cmd_examine("A3", "INBOX").unwrap().to_vec(),
        cmd_uid_search_unseen("A4").to_vec(),
        cmd_uid_search_since("A4", since).to_vec(),
        cmd_uid_fetch("A5", &[1, 2]).unwrap().to_vec(),
        cmd_logout("A6").to_vec(),
    ];
    for cmd in &all {
        let text = String::from_utf8(cmd.clone()).unwrap();
        assert!(
            text.ends_with("\r\n") && text.matches("\r\n").count() == 1,
            "{text:?}"
        );
        let upper = text.to_ascii_uppercase();
        for verb in ["SELECT", "STORE", "EXPUNGE", "COPY", "MOVE", "BODY["] {
            assert!(!upper.contains(verb), "{verb} in {text:?}");
        }
    }
    assert_eq!(
        String::from_utf8(cmd_uid_search_since("A4", since).to_vec()).unwrap(),
        "A4 UID SEARCH SINCE 4-Nov-2026\r\n"
    );
    assert_eq!(
        String::from_utf8(cmd_uid_fetch("A5", &[1, 2]).unwrap().to_vec()).unwrap(),
        "A5 UID FETCH 1,2 (UID FLAGS INTERNALDATE BODY.PEEK[HEADER.FIELDS (FROM SUBJECT MESSAGE-ID)]<0.8192>)\r\n"
    );
    // The header is fetched in part, so a sender cannot push one message's
    // literal past MAX_LITERAL; a full batch fits MAX_RESPONSE with the
    // reserved per-response overhead, though long FLAGS or unsolicited
    // responses can still exhaust it.
    assert!(FETCH_ITEMS.ends_with(&format!("]<0.{FETCH_HEADER_BYTES}>)")));
    assert_eq!(
        String::from_utf8(cmd_authenticate_plain("A2", "me", "pw").unwrap().to_vec()).unwrap(),
        "A2 AUTHENTICATE PLAIN AG1lAHB3\r\n"
    );
    assert_eq!(
        cmd_uid_fetch("A5", &vec![1; MAX_UIDS + 1]).err(),
        Some(ProtoError::BodyLimit("uids"))
    );
    assert!(cmd_uid_fetch("A5", &[]).is_err());
}

#[test]
fn status_code_word_is_limited_to_recognized_protocol_constants() {
    let st = status(&one(
        b"A2 NO [AUTHENTICATIONFAILED] Invalid credentials hunter2\r\n",
    ))
    .unwrap();
    assert_eq!(st.kind, StatusKind::No);
    assert_eq!(st.code_word().as_deref(), Some("AUTHENTICATIONFAILED"));
    let st = status(&one(b"A2 OK [read-write] done\r\n")).unwrap();
    assert_eq!(st.code_word().as_deref(), Some("READ-WRITE"));
    let st = status(&one(b"A2 NO [DUMMY7PASS] rejected\r\n")).unwrap();
    assert_eq!(st.code_word(), None);
    let st = status(&one(b"A2 NO [\x1b[31mX\x07 y] z\r\n")).unwrap();
    assert_eq!(st.code_word(), None);
}

#[test]
fn percent_encoding_keeps_message_ids_link_safe() {
    assert_eq!(percent_encode("abc.1@host"), "abc.1@host");
    assert_eq!(percent_encode("a b#c/\"<>"), "a%20b%23c%2F%22%3C%3E");
}

#[test]
fn hostile_encoded_word_run_stays_raw_and_bounded() {
    let hostile = "=?a?Q? ".repeat(10_000);
    assert_eq!(decode_words(&hostile), hostile);
}

/// HUNT2-perf-svc-23: a reply fed one byte at a time must parse to exactly
/// what one whole-buffer parse gives, without restarting from byte 0.
#[test]
fn resumed_parse_matches_a_whole_buffer_parse_byte_by_byte() {
    let wire: &[u8] = b"* 1 FETCH (UID 7 BODY[HEADER] {10}\r\nA: b\r\n\r\n\r\n FLAGS (\\Seen) X {3+}\r\nabc)\r\n* SEARCH 1 2\r\n+ {5}\r\nA9 OK done\r\n";
    let mut whole = Vec::new();
    let mut rest = wire;
    while let Some((response, used)) = parse_response(rest).unwrap() {
        whole.push(response);
        rest = &rest[used..];
    }
    assert_eq!(whole.len(), 4);
    assert!(rest.is_empty());

    let mut fed = Vec::new();
    let mut buf = Vec::new();
    let mut resume = Resume::default();
    for &byte in wire {
        buf.push(byte);
        while let Some((response, used)) = parse_response_resume(&buf, &mut resume).unwrap() {
            assert_eq!(resume, Resume::default(), "a returned response resets it");
            fed.push(response);
            buf.drain(..used);
        }
    }
    assert_eq!(fed, whole);
    assert!(buf.is_empty());
}

/// HUNT2-perf-svc-23: an incomplete parse records how far it got. Before the
/// fix every read rescanned the buffer from byte 0, so a 1 MiB `* SEARCH`
/// line arriving in small reads cost quadratic work.
#[test]
fn incomplete_parse_records_the_scanned_prefix() {
    // An unterminated line: everything but a possible trailing CR is done.
    let mut buf = b"* SEARCH".to_vec();
    buf.extend(b" 123456".repeat(10_000));
    let mut resume = Resume::default();
    assert_eq!(parse_response_resume(&buf, &mut resume), Ok(None));
    assert_eq!(resume.pos, 0);
    assert_eq!(resume.scanned, buf.len() - 1);

    // A CRLF split across two reads is still found.
    buf.push(b'\r');
    assert_eq!(parse_response_resume(&buf, &mut resume), Ok(None));
    assert_eq!(resume.scanned, buf.len() - 1);
    buf.push(b'\n');
    let (response, used) = parse_response_resume(&buf, &mut resume)
        .unwrap()
        .expect("complete");
    assert_eq!(used, buf.len());
    assert_eq!(search(&response).unwrap().unwrap().len(), 10_000);

    // An announced literal is skipped, not rescanned, while it arrives.
    let mut buf = b"* 1 FETCH (BODY[] {10}\r\n".to_vec();
    let after_literal = buf.len() + 10;
    let mut resume = Resume::default();
    for byte in b"0123456789" {
        assert_eq!(parse_response_resume(&buf, &mut resume), Ok(None));
        assert_eq!((resume.pos, resume.scanned), (after_literal, after_literal));
        buf.push(*byte);
    }
    buf.extend_from_slice(b")\r\n");
    assert!(parse_response_resume(&buf, &mut resume).unwrap().is_some());

    // Successive reads scan only their new bytes, so total work stays linear
    // in the bytes buffered rather than quadratic in the number of reads.
    super::reset_crlf_scan_bytes();
    let mut buf = b"* SEARCH".to_vec();
    let mut resume = Resume::default();
    for _ in 0..2_000 {
        buf.extend_from_slice(b" 123456");
        assert_eq!(parse_response_resume(&buf, &mut resume), Ok(None));
    }
    let scanned = super::crlf_scan_bytes();
    assert!(
        scanned <= buf.len() * 2,
        "scanned {scanned} bytes while growing to {}; a rescan from zero is quadratic",
        buf.len()
    );

    // The line bound still applies to a resumed scan.
    let mut buf = vec![b'a'; MAX_LINE];
    let mut resume = Resume::default();
    assert_eq!(parse_response_resume(&buf, &mut resume), Ok(None));
    buf.push(b'a');
    assert_eq!(
        parse_response_resume(&buf, &mut resume),
        Err(ProtoError::BodyLimit("line"))
    );
}
