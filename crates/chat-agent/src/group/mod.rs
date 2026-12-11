//! 群聊处理 —— LocalDevAgent 没有的模块。
//!
//! 三件事：
//!   1. **成员独立记忆** —— 群里每个人都有自己的偏好/事实记忆，互不干扰。
//!   2. **群聊去重** —— "明辨什么话说过了什么话没说过，说过的不要再说"。
//!   3. **吵架分析** —— 多人吵架时识别参与方、劝架、拉偏架逻辑。

pub mod dedup;
pub mod member_memory;

pub use dedup::{DedupHint, GroupDedup};
pub use member_memory::GroupMemberMemory;
