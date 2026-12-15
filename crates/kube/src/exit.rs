//! How a verb ends when it doesn't go on: most with an error and 2, as wrath's commands do. A guard
//! says why it waits or refuses on its output instead, with 75 to wait.

pub struct Exit {
    pub code: u8,
    pub message: String,
    /// Whether it's an error, said as one on the errors, rather than said on the output.
    pub error: bool,
}

impl Exit {
    pub fn error(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            error: true,
        }
    }

    pub fn said(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            error: false,
        }
    }

    /// Asks the switch to try again later, for `why`.
    pub fn wait(why: impl Into<String>) -> Self {
        Self::said(75, why)
    }

    /// Stops the switch, for `why`.
    pub fn refuse(why: impl Into<String>) -> Self {
        Self::said(1, why)
    }
}

impl From<String> for Exit {
    fn from(message: String) -> Self {
        Self::error(2, message)
    }
}

impl From<&str> for Exit {
    fn from(message: &str) -> Self {
        Self::error(2, message)
    }
}
