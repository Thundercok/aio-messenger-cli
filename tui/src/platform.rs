use ratatui::{
    style::{Color, Modifier, Style},
    text::Span,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    Messenger,
    IMessage,
    Zalo,
    Other,
}

impl Platform {
    pub fn from_member_id(user_id: &str) -> Option<Self> {
        if user_id.starts_with("@zalo_") || user_id.starts_with("@zalobot") {
            Some(Self::Zalo)
        } else if user_id.starts_with("@imessage_") || user_id.starts_with("@imessagebot") {
            Some(Self::IMessage)
        } else if user_id.starts_with("@facebook_") || user_id.starts_with("@facebookbot") {
            Some(Self::Messenger)
        } else {
            None
        }
    }

    pub fn badge_text(self) -> &'static str {
        match self {
            Self::Messenger => "[M]",
            Self::IMessage => "[i]",
            Self::Zalo => "[Z]",
            Self::Other => "[•]",
        }
    }

    pub fn color(self) -> Color {
        match self {
            Self::Messenger => Color::LightBlue,
            Self::IMessage => Color::LightGreen,
            Self::Zalo => Color::LightCyan,
            Self::Other => Color::DarkGray,
        }
    }

    pub fn badge_span(self) -> Span<'static> {
        Span::styled(
            self.badge_text(),
            Style::default()
                .fg(self.color())
                .add_modifier(Modifier::BOLD),
        )
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum PlatformFilter {
    #[default]
    All,
    Messenger,
    IMessage,
    Zalo,
}

impl PlatformFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Messenger,
            Self::Messenger => Self::IMessage,
            Self::IMessage => Self::Zalo,
            Self::Zalo => Self::All,
        }
    }

    pub fn matches(self, platform: Platform) -> bool {
        match self {
            Self::All => true,
            Self::Messenger => platform == Platform::Messenger,
            Self::IMessage => platform == Platform::IMessage,
            Self::Zalo => platform == Platform::Zalo,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Messenger => "Messenger",
            Self::IMessage => "iMessage",
            Self::Zalo => "Zalo",
        }
    }

    pub fn color(self) -> Color {
        match self {
            Self::All => Color::DarkGray,
            Self::Messenger => Platform::Messenger.color(),
            Self::IMessage => Platform::IMessage.color(),
            Self::Zalo => Platform::Zalo.color(),
        }
    }

    pub fn from_arg(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "a" | "all" => Some(Self::All),
            "m" | "meta" | "fb" | "messenger" => Some(Self::Messenger),
            "i" | "im" | "imessage" => Some(Self::IMessage),
            "z" | "zalo" => Some(Self::Zalo),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeStatus {
    Checking,
    Connected,
    LoggedOut(String),
    Offline,
    Unconfigured,
}

impl BridgeStatus {
    pub fn dot_color(&self) -> Color {
        match self {
            Self::Connected => Color::Green,
            Self::LoggedOut(_) => Color::Yellow,
            Self::Offline => Color::Red,
            Self::Checking | Self::Unconfigured => Color::DarkGray,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Checking => "checking".into(),
            Self::Connected => "connected".into(),
            Self::LoggedOut(reason) if reason.is_empty() => "logged out".into(),
            Self::LoggedOut(reason) => format!("logged out ({reason})"),
            Self::Offline => "offline".into(),
            Self::Unconfigured => "unconfigured".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeHealth {
    pub meta: BridgeStatus,
    pub imessage: BridgeStatus,
    pub zalo: BridgeStatus,
}

impl Default for BridgeHealth {
    fn default() -> Self {
        Self {
            meta: BridgeStatus::Checking,
            imessage: BridgeStatus::Checking,
            zalo: BridgeStatus::Checking,
        }
    }
}

impl BridgeHealth {
    /// Compact `M● i● Z●` indicator spans. A platform that is not set up here at all (always
    /// iMessage and Zalo in direct mode) gets no dot: a gray dot reads as "something is off".
    pub fn dot_spans(&self) -> Vec<Span<'static>> {
        let mut out = Vec::with_capacity(8);
        let items = [("M", &self.meta), ("i", &self.imessage), ("Z", &self.zalo)];
        for (ch, st) in items {
            if *st == BridgeStatus::Unconfigured {
                continue;
            }
            if !out.is_empty() {
                out.push(Span::raw(" "));
            }
            out.push(Span::styled(ch, Style::default().fg(Color::DarkGray)));
            out.push(Span::styled("●", Style::default().fg(st.dot_color())));
        }
        out
    }

    pub fn dot_width(&self) -> usize {
        self.dot_spans()
            .iter()
            .map(|s| s.content.chars().count())
            .sum()
    }

    pub fn warning_banner(&self) -> Option<String> {
        let mut issues = Vec::new();
        match &self.meta {
            BridgeStatus::Offline => issues.push("Messenger offline (./aio-messenger)"),
            BridgeStatus::LoggedOut(_) => issues.push("Messenger logged out (/login)"),
            _ => {}
        }
        if matches!(self.imessage, BridgeStatus::Offline) {
            issues.push("iMessage offline");
        }
        match &self.zalo {
            BridgeStatus::Offline => issues.push("Zalo offline"),
            BridgeStatus::LoggedOut(_) => issues.push("Zalo logged out"),
            _ => {}
        }
        if issues.is_empty() {
            None
        } else {
            Some(issues.join(" · "))
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "Meta: {} · iMessage: {} · Zalo: {}",
            self.meta.label(),
            self.imessage.label(),
            self.zalo.label()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_that_are_not_set_up_get_no_dot() {
        let text = |h: &BridgeHealth| {
            h.dot_spans()
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        let direct = BridgeHealth {
            meta: BridgeStatus::Connected,
            imessage: BridgeStatus::Unconfigured,
            zalo: BridgeStatus::Unconfigured,
        };
        assert_eq!(text(&direct), "M●");
        assert_eq!(direct.dot_width(), 2);
        let all = BridgeHealth::default();
        assert_eq!(text(&all), "M● i● Z●");
        assert_eq!(all.dot_width(), 8);
    }

    #[test]
    fn classifies_all_three_bridges() {
        assert_eq!(
            Platform::from_member_id("@facebook_123:localhost"),
            Some(Platform::Messenger)
        );
        assert_eq!(
            Platform::from_member_id("@facebookbot:localhost"),
            Some(Platform::Messenger)
        );
        assert_eq!(
            Platform::from_member_id("@imessage_123:localhost"),
            Some(Platform::IMessage)
        );
        assert_eq!(
            Platform::from_member_id("@zalo_184868:localhost"),
            Some(Platform::Zalo)
        );
        assert_eq!(
            Platform::from_member_id("@zalobot:localhost"),
            Some(Platform::Zalo)
        );
        assert_eq!(Platform::from_member_id("@me:localhost"), None);
    }

    #[test]
    fn platform_filter_cycles_cleanly() {
        let f = PlatformFilter::All;
        assert_eq!(f.next(), PlatformFilter::Messenger);
        assert_eq!(f.next().next(), PlatformFilter::IMessage);
        assert_eq!(f.next().next().next(), PlatformFilter::Zalo);
        assert_eq!(f.next().next().next().next(), PlatformFilter::All);
    }
}
