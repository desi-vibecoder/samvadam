use crate::transport::TransportMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrcCommand {
    Nick(String),
    Who,
    Msg { target: String, text: String },
    Slap(String),
    Mode(TransportMode),
    Join(String),
    Clear,
    Wipe,
    Help,
    SendText(String),
    Unknown(String),
}

pub fn parse_input(raw: &str) -> Option<IrcCommand> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('/') {
        return Some(IrcCommand::SendText(trimmed.to_string()));
    }

    let mut parts = trimmed[1..].splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    Some(match cmd.as_str() {
        "nick" | "name" => {
            if rest.is_empty() {
                IrcCommand::Unknown("usage: /nick <new_name>".into())
            } else {
                IrcCommand::Nick(rest.chars().take(24).collect())
            }
        }
        "who" | "peers" => IrcCommand::Who,
        "msg" | "dm" | "pm" => {
            let mut sub = rest.splitn(2, char::is_whitespace);
            let target = sub.next().unwrap_or("").trim();
            let text = sub.next().unwrap_or("").trim();
            if target.is_empty() || text.is_empty() {
                IrcCommand::Unknown("usage: /msg <nick|peer_id> <message>".into())
            } else {
                IrcCommand::Msg {
                    target: target.to_string(),
                    text: text.to_string(),
                }
            }
        }
        "slap" => {
            if rest.is_empty() {
                IrcCommand::Unknown("usage: /slap <nick|peer_id>".into())
            } else {
                IrcCommand::Slap(rest.to_string())
            }
        }
        "mode" | "transport" => {
            if let Some(mode) = TransportMode::parse_str(rest) {
                IrcCommand::Mode(mode)
            } else {
                IrcCommand::Unknown("usage: /mode <sound|wifi|ble|auto>".into())
            }
        }
        "join" | "channel" | "ch" => {
            if rest.is_empty() {
                IrcCommand::Unknown("usage: /join <#channel>".into())
            } else {
                let ch = if rest.starts_with('#') {
                    rest.to_string()
                } else {
                    format!("#{rest}")
                };
                IrcCommand::Join(ch)
            }
        }
        "clear" => IrcCommand::Clear,
        "wipe" | "panic" => IrcCommand::Wipe,
        "help" | "?" => IrcCommand::Help,
        other => IrcCommand::Unknown(format!("unknown command '/{other}'. Try /help")),
    })
}

pub const HELP_TEXT: &str = "\
Commands:
  /nick <name>            Change display nickname
  /who                    List reachable peers & active transports
  /msg <peer> <text>      Send E2EE private message
  /slap <peer>            Slap a peer with a large trout
  /mode <sound|wifi|ble|auto>  Switch active transport
  /join <#channel>        Switch or create a channel
  /clear                  Clear local message view
  /wipe                   Emergency panic wipe (resets keys & storage)
  /help                   Show this help";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_irc_commands() {
        assert_eq!(
            parse_input("/mode sound"),
            Some(IrcCommand::Mode(TransportMode::SoundOnly))
        );
        assert_eq!(
            parse_input("/msg @alice secret hi"),
            Some(IrcCommand::Msg {
                target: "@alice".into(),
                text: "secret hi".into()
            })
        );
        assert_eq!(
            parse_input("/join disaster"),
            Some(IrcCommand::Join("#disaster".into()))
        );
        assert_eq!(
            parse_input("hello world"),
            Some(IrcCommand::SendText("hello world".into()))
        );
    }
}
