//! 多行内联文字标注输入状态机（支持 Unicode 中文光标/选区与 IMM32 组合态防误提交）。

use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_A, VK_BACK, VK_DELETE, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT,
};

/// 多行文本编辑语义动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEditAction {
    Ignored,
    Changed,
    Commit,
    Cancel,
}

/// 支持换行与中文 IMM32 组合态的多行文字输入状态。
#[derive(Debug, Default, Clone)]
pub struct MultilineTextInput {
    pub text: String,
    pub cursor: usize,
    pub anchor: usize,
    pub ime_composing: bool,
    pub ime_comp_str: String,
}

impl MultilineTextInput {
    pub fn from_text(initial: &str) -> Self {
        let len = initial.chars().count();
        Self {
            text: initial.to_string(),
            cursor: len,
            anchor: len,
            ime_composing: false,
            ime_comp_str: String::new(),
        }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.cursor == self.anchor {
            None
        } else {
            Some((self.cursor.min(self.anchor), self.cursor.max(self.anchor)))
        }
    }

    fn char_to_byte(&self, idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    fn delete_selection(&mut self) -> bool {
        let Some((s, e)) = self.selection_range() else {
            return false;
        };
        let bs = self.char_to_byte(s);
        let be = self.char_to_byte(e);
        self.text.replace_range(bs..be, "");
        self.cursor = s;
        self.anchor = s;
        true
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|&c| c == '\n' || !c.is_control())
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        self.delete_selection();
        let byte_idx = self.char_to_byte(self.cursor);
        self.text.insert_str(byte_idx, &cleaned);
        self.cursor += cleaned.chars().count();
        self.anchor = self.cursor;
        true
    }

    pub fn handle_key(&mut self, vk: u32, ctrl: bool, shift: bool) -> TextEditAction {
        // 中文输入法组合态绝不拦截回车、退格或方向键。
        if self.ime_composing {
            return TextEditAction::Ignored;
        }
        if vk == VK_RETURN.0 as u32 {
            return if ctrl {
                TextEditAction::Commit
            } else {
                self.insert_str("\n");
                TextEditAction::Changed
            };
        }
        if vk == VK_ESCAPE.0 as u32 {
            return TextEditAction::Cancel;
        }
        if ctrl && vk == VK_A.0 as u32 {
            self.anchor = 0;
            self.cursor = self.char_len();
            return TextEditAction::Changed;
        }
        if vk == VK_LEFT.0 as u32 {
            if !shift {
                if let Some((s, _)) = self.selection_range() {
                    self.cursor = s;
                } else if self.cursor > 0 {
                    self.cursor -= 1;
                }
                self.anchor = self.cursor;
            } else if self.cursor > 0 {
                self.cursor -= 1;
            }
            return TextEditAction::Changed;
        }
        if vk == VK_RIGHT.0 as u32 {
            let len = self.char_len();
            if !shift {
                if let Some((_, e)) = self.selection_range() {
                    self.cursor = e;
                } else if self.cursor < len {
                    self.cursor += 1;
                }
                self.anchor = self.cursor;
            } else if self.cursor < len {
                self.cursor += 1;
            }
            return TextEditAction::Changed;
        }
        if vk == VK_HOME.0 as u32 {
            self.cursor = 0;
            if !shift {
                self.anchor = 0;
            }
            return TextEditAction::Changed;
        }
        if vk == VK_END.0 as u32 {
            self.cursor = self.char_len();
            if !shift {
                self.anchor = self.cursor;
            }
            return TextEditAction::Changed;
        }
        if vk == VK_BACK.0 as u32 {
            if self.delete_selection() {
                return TextEditAction::Changed;
            }
            if self.cursor > 0 {
                let s = self.char_to_byte(self.cursor - 1);
                let e = self.char_to_byte(self.cursor);
                self.text.replace_range(s..e, "");
                self.cursor -= 1;
                self.anchor = self.cursor;
                return TextEditAction::Changed;
            }
            return TextEditAction::Ignored;
        }
        if vk == VK_DELETE.0 as u32 {
            if self.delete_selection() {
                return TextEditAction::Changed;
            }
            if self.cursor < self.char_len() {
                let s = self.char_to_byte(self.cursor);
                let e = self.char_to_byte(self.cursor + 1);
                self.text.replace_range(s..e, "");
                return TextEditAction::Changed;
            }
            return TextEditAction::Ignored;
        }
        TextEditAction::Ignored
    }

    pub fn start_ime(&mut self) {
        // 仅在确认候选后替换选区，取消组词保留原文。
        self.ime_composing = true;
        self.ime_comp_str.clear();
    }

    pub fn update_ime(&mut self, comp: String) {
        self.ime_composing = true;
        self.ime_comp_str = comp;
    }

    pub fn commit_ime(&mut self, committed: &str) -> bool {
        self.ime_comp_str.clear();
        self.ime_composing = false;
        self.insert_str(committed)
    }

    pub fn end_ime(&mut self) {
        self.ime_composing = false;
        self.ime_comp_str.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ime_composing_blocks_enter_commit_and_ctrl_enter_commits() {
        let mut inp = MultilineTextInput::from_text("你好");
        inp.start_ime();
        inp.update_ime("shijie".to_string());
        assert_eq!(
            inp.handle_key(VK_RETURN.0 as u32, false, false),
            TextEditAction::Ignored
        );
        inp.commit_ime("世界");
        assert_eq!(inp.text, "你好世界");

        assert_eq!(
            inp.handle_key(VK_RETURN.0 as u32, false, false),
            TextEditAction::Changed
        );
        inp.insert_str("第二行");
        assert_eq!(inp.text, "你好世界\n第二行");
        assert_eq!(
            inp.handle_key(VK_RETURN.0 as u32, true, false),
            TextEditAction::Commit
        );
        assert_eq!(
            inp.handle_key(VK_ESCAPE.0 as u32, false, false),
            TextEditAction::Cancel
        );
    }
}
