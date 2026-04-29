/// ANSI colour helper for terminal output.
pub struct ColourHelper {
    enabled: bool,
}

impl ColourHelper {
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    fn c(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn path(&self, text: &str) -> String {
        self.c("1", text) // bold
    }

    pub fn label(&self, text: &str) -> String {
        self.c("36", text) // cyan
    }

    pub fn value(&self, text: &str) -> String {
        self.c("1;37", text) // bold white
    }

    pub fn warning(&self, text: &str) -> String {
        self.c("33", text) // yellow
    }

    pub fn ok(&self, text: &str) -> String {
        self.c("32", text) // green
    }
}
