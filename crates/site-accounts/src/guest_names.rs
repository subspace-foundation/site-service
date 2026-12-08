//! The names the central biller gives guests ("Wobbly Comet", or "Comet 417" when the pairs run
//! out), and the rule that keeps them out of accounts.
//!
//! A guest name is an adjective and a noun from these lists, or a noun and a three-digit number.
//! No account may take one ([`crate::rules::pilot_name`] refuses them), so a guest never shares
//! a name with an account: not in game, and not in what a zone stores under a name.

/// The first word of a guest name.
pub const ADJECTIVES: &[&str] = &[
    "Wobbly", "Sneaky", "Fuzzy", "Dizzy", "Jolly", "Grumpy", "Sleepy", "Bouncy", "Cosmic", "Lunar",
    "Zesty", "Plucky", "Rusty", "Shiny", "Wonky", "Snazzy", "Chunky", "Peppy", "Quirky", "Breezy",
    "Crispy", "Dapper", "Feisty", "Giddy", "Hasty", "Jumpy", "Lucky", "Mellow", "Nifty", "Perky",
    "Rowdy", "Sassy", "Upbeat", "Vivid", "Witty", "Zippy", "Sparkly", "Frosty", "Toasty",
    "Squeaky", "Clumsy", "Cheeky", "Gloomy", "Humble", "Jazzy", "Loopy", "Moody", "Nimble",
    "Plump", "Spunky", "Wiggly", "Zany", "Dusty", "Glowing", "Orbital", "Stellar", "Polar",
    "Velvet", "Tiny", "Mighty", "Gentle", "Brave", "Curious", "Fluffy",
];

/// The second word of a guest name (or the first, before a number).
pub const NOUNS: &[&str] = &[
    "Comet",
    "Nebula",
    "Quasar",
    "Pulsar",
    "Asteroid",
    "Meteor",
    "Rocket",
    "Satellite",
    "Galaxy",
    "Orbit",
    "Crater",
    "Moonbeam",
    "Stardust",
    "Eclipse",
    "Photon",
    "Neutron",
    "Saucer",
    "Probe",
    "Lander",
    "Rover",
    "Shuttle",
    "Beacon",
    "Cosmonaut",
    "Starling",
    "Sunspot",
    "Gizmo",
    "Waffle",
    "Pickle",
    "Noodle",
    "Muffin",
    "Pancake",
    "Teapot",
    "Walrus",
    "Penguin",
    "Otter",
    "Badger",
    "Llama",
    "Narwhal",
    "Platypus",
    "Octopus",
    "Hamster",
    "Goose",
    "Yak",
    "Moose",
    "Biscuit",
    "Gadget",
    "Sprocket",
    "Widget",
    "Tadpole",
    "Kumquat",
    "Turnip",
    "Radish",
    "Pretzel",
    "Mango",
    "Ferret",
    "Starfish",
    "Jellyfish",
    "Puffin",
    "Capybara",
    "Lemur",
];

/// Whether `name` has the form of a guest name: an adjective and a noun from the lists, or a noun
/// and a number from 100 to 999, one space apart, in any case.
pub fn is_guest_name(name: &str) -> bool {
    let Some((first, second)) = name.split_once(' ') else {
        return false;
    };
    let is = |list: &[&str], w: &str| list.iter().any(|x| x.eq_ignore_ascii_case(w));
    (is(ADJECTIVES, first) && is(NOUNS, second))
        || (is(NOUNS, first)
            && second.len() == 3
            && second.bytes().all(|b| b.is_ascii_digit())
            && !second.starts_with('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_forms_are_recognised_in_any_case_and_nothing_else() {
        for yes in [
            "Wobbly Comet",
            "wobbly comet",
            "WOBBLY COMET",
            "Comet 417",
            "comet 100",
            "Lemur 999",
        ] {
            assert!(is_guest_name(yes), "{yes}");
        }
        for no in [
            "Wobbly",
            "WobblyComet",
            "Wobbly-Comet",
            "Comet Wobbly",
            "Wobbly Comet 1",
            "Comet 99",
            "Comet 1000",
            "Comet 042",
            "Nova",
            "Wobbly Nova",
            "Pilot 417",
        ] {
            assert!(!is_guest_name(no), "{no}");
        }
    }

    #[test]
    fn the_lists_have_no_repeats_and_every_guest_name_fits_the_game() {
        for list in [ADJECTIVES, NOUNS] {
            let mut seen = std::collections::HashSet::new();
            for w in list {
                assert!(seen.insert(w.to_ascii_lowercase()), "{w} twice");
                assert!(w.bytes().all(|b| b.is_ascii_alphabetic()), "{w}");
            }
        }
        for a in ADJECTIVES {
            for n in NOUNS {
                assert!(a.len() + 1 + n.len() <= crate::rules::NAME_MAX, "{a} {n}");
            }
        }
        for n in NOUNS {
            assert!(n.len() + 4 <= crate::rules::NAME_MAX, "{n} 999");
        }
    }
}
