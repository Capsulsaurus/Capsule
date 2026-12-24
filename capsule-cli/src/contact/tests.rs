use super::*;

#[test]
fn a_number_is_laid_out_in_lines_a_person_can_read_aloud() {
    let contact = Contact {
        user_id: Uuid::nil(),
        safety_number: ["12345"; 12].join(" "),
        standing: ContactStanding::Unverified,
    };
    let laid_out = lay_out(&contact);
    let lines: Vec<_> = laid_out.lines().collect();
    assert_eq!(lines, ["    12345 12345 12345 12345"; 3]);
}

#[test]
fn a_changed_key_is_told_apart_from_one_never_compared() {
    assert!(standing_line(ContactStanding::Changed).contains("refused"));
    assert!(standing_line(ContactStanding::Unverified).contains("have not compared"));
    assert_eq!(
        serde_json::to_value(ContactStanding::Changed).unwrap(),
        "changed"
    );
}
