//! Window status (draft 24): OSC 7501's program status records. The words
//! every viewer uses and when to tell the user live once, in `pw_status`;
//! presenters decide only how (a title mark, a taskbar's progress, a
//! notification, the screen reader).

pub use pw_status::{Alert, Records, alert, mark, needs_user, state, under};
