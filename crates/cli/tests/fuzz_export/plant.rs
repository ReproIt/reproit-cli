//! Values of a person and of a private network, each noted so that the test can look for it.

use crate::dst::Rng;
use crate::secret::{Kind, Secret};

const FIRST: [&str; 6] = ["Quilla", "Zbigniew", "Xiomara", "Jacquetta", "Wojciech", "Kvetoslava"];
/// Letters that no word of the file has together.
const RARE: &str = "qxzjkvw";

pub struct Person<'a> {
    pub rng: &'a mut Rng,
    pub gone: Vec<Secret>,
}

impl<'a> Person<'a> {
    pub fn new(rng: &'a mut Rng) -> Self {
        Self { rng, gone: Vec::new() }
    }

    fn plant(&mut self, text: String, kind: Kind) -> String {
        self.gone.push(Secret { text: text.clone(), kind });
        text
    }

    pub fn word(&mut self) -> String {
        let len = self.rng.between(6, 9);
        self.rng.text(RARE, len)
    }

    pub fn first(&mut self) -> String {
        let name = (*self.rng.pick(&FIRST)).to_owned();
        self.plant(name, Kind::Short)
    }

    pub fn name(&mut self) -> String {
        let last = self.word();
        let last = self.plant(last, Kind::Short);
        format!("{} {last}", self.first())
    }

    /// A user name, also one that a real capture has seen before.
    pub fn email(&mut self) -> String {
        let (user, host) = (self.word(), self.word());
        let user = self.plant(user, Kind::Short);
        let host = self.plant(host, Kind::Short);
        format!("{user}{}@{host}.{}", self.rng.below(90), self.rng.pick(&["com", "co.uk", "dev"]))
    }

    pub fn phone(&mut self) -> String {
        let digits = self.rng.text("23456789", 10);
        if self.rng.chance(50) {
            let digits = "1".to_owned() + &digits;
            self.plant(digits.clone(), Kind::Card);
            return "+".to_owned() + &digits;
        }
        let parts = [&digits[..3], &digits[3..6], &digits[6..]];
        let shown = format!("({}) {}-{}", parts[0], parts[1], parts[2]);
        self.plant(shown, Kind::Card)
    }

    pub fn digits(&mut self) -> String {
        let digits = self.rng.text("23456789", 9);
        self.plant(digits, Kind::Card)
    }

    pub fn hex(&mut self, len: usize) -> String {
        let text = self.rng.text("23456789abcdef", len);
        self.plant(text, Kind::Long)
    }

    pub fn uuid(&mut self) -> String {
        let hex = self.rng.text("23456789abcdef", 32);
        let parts = [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]];
        let uuid = parts.join("-");
        self.plant(uuid[24..].to_owned(), Kind::Long);
        self.plant(uuid, Kind::Long)
    }

    pub fn token(&mut self) -> String {
        let token = Secret::token(self.rng);
        self.gone.push(token.clone());
        token.text
    }

    pub fn secret(&mut self) -> String {
        let kind = *self.rng.pick(&[Kind::Long, Kind::Token, Kind::Pin, Kind::Card]);
        let secret = Secret::new(self.rng, kind);
        self.gone.push(secret.clone());
        secret.text
    }

    pub fn ip(&mut self) -> String {
        let ip = format!("10.{}.{}.{}", self.rng.between(20, 250), self.rng.below(250), 77);
        self.plant(ip, Kind::Short)
    }

    pub fn host(&mut self) -> String {
        let word = self.word();
        self.plant(word, Kind::Short) + self.rng.pick(&[".internal", ".corp.example.com", ".local"])
    }

    pub fn path(&mut self) -> String {
        let user = self.word();
        let user = self.plant(user, Kind::Short);
        let root = *self.rng.pick(&["/Users/", "/home/", "C:\\Users\\"]);
        format!("{root}{user}/app")
    }

    pub fn sentence(&mut self) -> String {
        let (name, email, phone) = (self.name(), self.email(), self.phone());
        match self.rng.below(4) {
            0 => format!("Call {name} at {phone}"),
            1 => format!("{email}, \"{name}\"\nsee {}", self.path()),
            2 => format!("it's {name}'s order"),
            _ => format!("https://{name}:{}@{}/x?to={email}", self.token(), self.host())
                .replace(' ', ""),
        }
    }

    /// A text as a neutral column holds it.
    pub fn any(&mut self) -> String {
        match self.rng.below(11) {
            0 => self.name(),
            1 => self.email(),
            2 => self.phone(),
            3 => self.uuid(),
            4 => self.token(),
            5 => self.ip(),
            6 => self.host(),
            7 => self.path(),
            8 => self.hex(24),
            9 => self.digits(),
            _ => self.sentence(),
        }
    }
}
