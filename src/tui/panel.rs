#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Servers,
    Players,
    Mappings,
    Logs,
}

impl Panel {
    pub fn next(self) -> Self {
        match self {
            Panel::Servers => Panel::Players,
            Panel::Players => Panel::Mappings,
            Panel::Mappings => Panel::Logs,
            Panel::Logs => Panel::Servers,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Panel::Servers => Panel::Logs,
            Panel::Players => Panel::Servers,
            Panel::Mappings => Panel::Players,
            Panel::Logs => Panel::Mappings,
        }
    }
}
