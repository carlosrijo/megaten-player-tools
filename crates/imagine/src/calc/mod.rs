//! Port of `src/Calc/*.cs`: effects and bonus math.

// The checks keep the C# shape (nested ifs, index loops) so each line can be compared with the original.
#![allow(clippy::collapsible_if, clippy::needless_range_loop, clippy::type_complexity, clippy::too_many_arguments, clippy::manual_range_contains)]
pub mod effect;
pub mod tooltip_parser;
pub mod bonuses;
pub mod character_hp_mp;
pub mod enchant_text;
pub mod item_effects;
pub mod gear_effects;
pub mod character_extras;
pub mod expertise_cap;
pub mod digitalize;
pub mod summoner;
pub mod live_effects;
