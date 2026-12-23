//! The Mac installer manages whole app bundles in the user's Applications
//! directory. There is no directory editor, shell link, or launch command.
use super::*;

impl InstallerView {
    pub(super) fn macos(&self) -> bool {
        self.platform == Platform::MacOS
    }

    pub(super) fn render_macos_install(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.text("directory.label")),
            )
            .child(
                div()
                    .id("mac-install-directory")
                    .aria_label(self.text("directory.aria"))
                    .whitespace_normal()
                    .child(self.options.install_dir.to_string_lossy().into_owned()),
            )
            .when(self.has_component_choices(), |column| {
                column.child(self.render_components(cx))
            })
            .child(
                Checkbox::new("consent")
                    .label(self.text(if self.demo() {
                        "consent.demo"
                    } else {
                        "consent.install"
                    }))
                    .checked(self.accepted)
                    .disabled(self.demo())
                    .on_change(cx.listener(|view, checked, _, cx| {
                        if !view.demo() && view.state.ready_for_action() {
                            view.accepted = *checked;
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }

    pub(super) fn macos_description(&self) -> String {
        match self.phase() {
            UiPhase::Ready if self.modify() => self.localized(
                "勾选要保留的应用。取消勾选会移除该应用包，修改过的应用包不会被覆盖或删除。",
                "Select the apps to keep. Unchecked apps will be removed. Modified app bundles cannot be replaced or removed.",
            ),
            UiPhase::Ready if self.repair() => self.localized(
                "使用此安装器补回缺失的应用包，保留已安装的组件选择。",
                "Use this installer to restore missing app bundles and keep your component choices.",
            ),
            UiPhase::Ready if self.recover() => self.localized(
                "检查上一次中断的操作，根据保存的记录恢复或确认更改。",
                "Check the interrupted operation and use its saved records to restore or confirm the changes.",
            ),
            UiPhase::Succeeded if self.uninstall() => self.localized(
                "已移除受管的应用包。",
                "The managed app bundles have been removed.",
            ),
            UiPhase::Succeeded if self.recover() => self.localized(
                "重新打开安装器即可查看可用的操作。",
                "Open the installer again to see the available actions.",
            ),
            UiPhase::Succeeded => self.localized(
                "在访达中打开个人目录下的“应用程序”文件夹，即可启动应用。",
                "Open the Applications folder in your home folder in Finder to launch the app.",
            ),
            UiPhase::Unknown | UiPhase::Failed => self.localized(
                "请查看下方说明。重新打开此安装器可检查当前安装状态。",
                "Check the details below. Reopen this installer to inspect the current installation.",
            ),
            _ => self.localized(
                "正在处理应用包，请保持此窗口打开。",
                "Working on app bundles. Keep this window open.",
            ),
        }
    }
}
