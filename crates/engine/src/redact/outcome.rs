//! Redaction of a replayed outcome that `keep` stores as the expected one.
//!
//! The replayed app gets masks for every secret input, but it makes some
//! values itself: a time from the recorded clock, a value from recorded
//! randomness, a constant. A time of 13 digits passes the Luhn check 1 time
//! in 10, so a new expected outcome can hold a card by the owner's rule
//! (decision 179). It gets the masks that record gives the expected outcome
//! of a capture, so the kept check holds no value in clear, and replay reads
//! it with the rule of `mask_match`.

use std::collections::BTreeSet;

use reproit_record::Outcome;

use super::{Redactor, Secrets};

impl Redactor {
    /// `outcome` masked as `redact` masks the expected outcome of a
    /// capture: the rules, then personal data by its shape, then each value
    /// found in the rest of the outcome. `random` holds the forms of the
    /// capture's random results (`random_forms`), which stay raw because
    /// replay needs them. Also returns the subject of each new mask.
    pub fn redact_outcome(
        &self,
        mut outcome: Outcome,
        random: BTreeSet<String>,
    ) -> (Outcome, BTreeSet<String>) {
        let mut secrets = Secrets {
            random,
            ..Secrets::default()
        };
        self.mask_parts(&mut outcome.headers, &mut outcome.body, &mut secrets);
        self.pii_outcome(&outcome, &mut secrets);
        let subjects = std::mem::take(&mut secrets.subjects);
        secrets.into_scrub(self).outcome(&mut outcome);
        (outcome, subjects)
    }
}

#[cfg(test)]
mod tests {
    use reproit_record::Body;
    use reproit_record::config::Redact;
    use serde_json::json;

    use super::*;
    use crate::redact::checked_key;

    const STAMP: u64 = 1_796_315_793_713;

    fn json_outcome(value: serde_json::Value) -> Outcome {
        Outcome::new(200, vec![], Body::Json { value }, None)
    }

    #[test]
    fn a_new_outcome_gets_the_masks_of_record() {
        let redactor = Redactor::with_key(Redact::default(), checked_key(&[7; 32]).unwrap());
        let mask = redactor.mask(&STAMP.to_string());
        let random = BTreeSet::from(["0123456789abcdef".to_owned()]);
        let outcome = json_outcome(json!({
            "at": STAMP,
            "text": format!("at {STAMP}"),
            "email": "ann@corp.io",
            "random": "0123456789abcdef",
            "n": 7,
        }));
        let (masked, subjects) = redactor.redact_outcome(outcome, random);
        let Body::Json { value } = &masked.body else {
            panic!("{:?}", masked.body);
        };
        assert_eq!(value["at"], json!(mask));
        assert_eq!(value["text"], json!(format!("at {mask}")));
        assert_eq!(value["email"], json!(redactor.mask("ann@corp.io")));
        assert_eq!(value["random"], json!("0123456789abcdef"));
        assert_eq!(value["n"], json!(7));
        assert_eq!(masked.body_digest, masked.body.digest());
        assert_eq!(subjects.len(), 2, "{subjects:?}");
        // A mask stays as it is, so a second pass changes nothing.
        let (again, _) = redactor.redact_outcome(masked.clone(), BTreeSet::new());
        assert_eq!(again, masked);
    }
}
