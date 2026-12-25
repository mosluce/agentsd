//! skill-direct-apply 2.5: skill change notices over the real store and
//! agent directory, with recording Discord and LINE channels: after a
//! change in chat every owner except the one who made it gets a direct
//! message (Discord, and LINE when linked) with the change and a link to
//! the skill's history; nothing goes to the conversation; failures never
//! touch the change.

use std::sync::{Arc, Mutex};

use agents_core::agent::Effort;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, OutboundContext,
    OutboundMessage, OutboundPurpose, OutboundTarget, TenantChannels,
};
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId, TenantRole};
use agents_store::{
    AgentDefinition, LineCodeKind, SkillChangeActor, SkillChatSource, SkillDraft, SkillRevision,
    Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agentsd::skill_notices::SkillNotifier;
use async_trait::async_trait;
use chrono::Utc;

const CONSOLE: &str = "https://agents.example.com/";
const OWNER: &str = "1001";
const OWNER2: &str = "1002";
const ADMIN: &str = "1003";

fn group() -> String {
    format!("C{:032x}", 0xabcu128)
}

/// Records what is sent through it; can fail every send.
struct Recorder {
    kind: &'static str,
    sent: Mutex<Vec<(OutboundTarget, String, OutboundContext)>>,
    fail: Mutex<bool>,
}

impl Recorder {
    fn new(kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            kind,
            sent: Mutex::new(Vec::new()),
            fail: Mutex::new(false),
        })
    }

    fn sent(&self) -> Vec<(OutboundTarget, String, OutboundContext)> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl ChannelAdapter for Recorder {
    fn kind(&self) -> &'static str {
        self.kind
    }

    async fn run(&self, _: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.send_with(target, msg, OutboundContext::default())
            .await
    }

    async fn send_with(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
        context: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        if *self.fail.lock().unwrap() {
            return Err(ChannelError::Other("closed".into()));
        }
        self.sent
            .lock()
            .unwrap()
            .push((target.clone(), msg.text, context));
        Ok(match target {
            OutboundTarget::Conversation(c) => c,
            _ => ConversationRef {
                channel_kind: self.kind.into(),
                channel_key: "x".into(),
                conversation_key: "x".into(),
            },
        })
    }

    async fn indicate_working(&self, _: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// The tenants' channels: either kind may be missing.
struct Channels {
    discord: Option<Arc<Recorder>>,
    line: Option<Arc<Recorder>>,
}

impl TenantChannels for Channels {
    fn channel(&self, _: TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        let found = match kind {
            "discord" => self.discord.clone(),
            "line" => self.line.clone(),
            _ => None,
        };
        found.map(|c| c as Arc<dyn ChannelAdapter>)
    }

    fn supports(&self, kind: &str) -> bool {
        matches!(kind, "discord" | "line")
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    notifier: Arc<SkillNotifier>,
    discord: Arc<Recorder>,
    line: Arc<Recorder>,
    tenant: TenantId,
    agent: AgentSpec,
}

impl Rig {
    async fn new() -> Self {
        Self::with(true, true, true).await
    }

    /// `second_owner`: whether [`OWNER2`] is an owner too.
    async fn with(discord_up: bool, line_up: bool, second_owner: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let tenant = store.operator().create_tenant("A", OWNER).await.unwrap().id;
        let t = store.tenant(tenant);
        if second_owner {
            t.add_member(OWNER2, TenantRole::Owner).await.unwrap();
        }
        t.add_member(ADMIN, TenantRole::Admin).await.unwrap();
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        );
        let agent = directory
            .create(
                tenant,
                AgentDefinition {
                    slug: AgentId::new("alpha").unwrap(),
                    name: "Alpha".into(),
                    model: "m".into(),
                    effort: Effort::Medium,
                    network: NetworkMode::None,
                    instructions: String::new(),
                    connectors: vec![],
                    resources: None,
                    disabled: false,
                },
            )
            .await
            .unwrap();
        let discord = Recorder::new("discord");
        let line = Recorder::new("line");
        let channels = Arc::new(Channels {
            discord: discord_up.then(|| discord.clone()),
            line: line_up.then(|| line.clone()),
        });
        let notifier = Arc::new(SkillNotifier::new(store.clone(), directory, channels));
        notifier.set_console_url(CONSOLE);
        Self {
            _dir: dir,
            store,
            notifier,
            discord,
            line,
            tenant,
            agent,
        }
    }

    /// Links `member`'s LINE account.
    async fn link_line(&self, member: &str, line_user: &str) {
        let _now = Utc::now();
        agents_store::testing::bind_line(&self.store, member, line_user, "Owner Two").await;
    }

    async fn claim_group(&self, group_id: &str, name: &str) {
        let now = Utc::now();
        let code = self
            .store
            .tenant(self.tenant)
            .create_line_code(LineCodeKind::Group, OWNER, now)
            .await
            .unwrap()
            .code;
        self.store
            .operator()
            .redeem_group_code(&code, group_id, name, 50, 10, now)
            .await
            .unwrap();
    }

    /// Creates 口語對照表 in the console, then updates it in chat as
    /// `actor`; returns the chat revision.
    async fn change_in_chat(&self, actor: SkillChangeActor) -> SkillRevision {
        let t = self.store.tenant(self.tenant);
        let created = t
            .create_skill(
                self.agent.key,
                &SkillDraft::new(
                    "口語對照表",
                    "When a customer orders with shorthand",
                    "老樣子 = A 款 10 箱",
                ),
                &SkillChangeActor::console(OWNER, None, TenantRole::Owner),
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
        t.update_skill(
            self.agent.key,
            created.skill.id,
            &SkillDraft::new(
                "口語對照表",
                "When a customer orders with shorthand",
                "老樣子 = A 款 12 箱",
            ),
            &actor,
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap()
        .revision
    }

    fn history_url(&self, r: &SkillRevision) -> String {
        format!(
            "https://agents.example.com/console/w/{}/agents/alpha/skills/{}/history?to={}#skill-compare",
            self.tenant, r.skill_id, r.id
        )
    }
}

fn line_group_actor(user: &str, role: TenantRole) -> SkillChangeActor {
    SkillChangeActor::chat(
        user,
        Some("阿明".into()),
        role,
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: None,
            channel_id: Some(group()),
            thread_id: Some(group()),
            run_id: "run-1".into(),
            source_excerpt: Some("記住：說「老樣子」就是指 A 款 12 箱".into()),
        },
    )
}

fn discord_dm_actor(user: &str) -> SkillChangeActor {
    SkillChangeActor::chat(
        user,
        Some("Boss".into()),
        TenantRole::Owner,
        SkillChatSource {
            channel_kind: "discord".into(),
            guild_id: None,
            channel_id: Some("dm-9".into()),
            thread_id: Some("dm-9".into()),
            run_id: "run-2".into(),
            source_excerpt: Some("remember this".into()),
        },
    )
}

fn conversation(kind: &str, channel: &str, conv: &str) -> OutboundTarget {
    OutboundTarget::Conversation(ConversationRef {
        channel_kind: kind.into(),
        channel_key: channel.into(),
        conversation_key: conv.into(),
    })
}

fn discord_dm(user: &str) -> OutboundTarget {
    OutboundTarget::DirectMessage {
        channel_kind: "discord".into(),
        user_id: user.into(),
    }
}

#[tokio::test]
async fn admin_change_in_a_group_is_sent_to_every_owner() {
    // spec agent-skills「admin 修改後通知 owner」
    let rig = Rig::new().await;
    rig.claim_group(&group(), "Family").await;
    rig.link_line(OWNER2, "Uowner2").await;
    let r = rig
        .change_in_chat(line_group_actor(ADMIN, TenantRole::Admin))
        .await;
    assert_eq!(rig.notifier.skill_changed(&r, false).await, 3);

    let discord = rig.discord.sent();
    let targets: Vec<_> = discord.iter().map(|s| s.0.clone()).collect();
    assert_eq!(targets, vec![discord_dm(OWNER), discord_dm(OWNER2)]);
    // The LINE-linked owner's push (1:1 chat keyed by the Discord id);
    // nothing in the group itself.
    let line = rig.line.sent();
    assert_eq!(line.len(), 1, "{line:?}");
    assert_eq!(line[0].0, conversation("line", "dm", OWNER2));

    let text = &discord[0].1;
    for needle in [
        "口語對照表",
        "修改了技能",
        "updated skill",
        "already in effect",
        "alpha (Alpha)",
        "阿明 (1003)",
        "admin",
        "LINE group \"Family\"",
        "- 老樣子 = A 款 10 箱",
        "+ 老樣子 = A 款 12 箱",
        &rig.history_url(&r),
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    assert_eq!(line[0].1, *text);
    for (_, _, ctx) in discord.iter().chain(line.iter()) {
        assert_eq!(ctx.purpose, OutboundPurpose::Proposal);
        assert_eq!(ctx.agent, Some(rig.agent.key));
    }
}

#[tokio::test]
async fn the_owner_who_made_the_change_is_not_told() {
    // spec agent-skills「owner 自己修改」
    let rig = Rig::with(true, true, false).await;
    let r = rig.change_in_chat(discord_dm_actor(OWNER)).await;
    assert_eq!(rig.notifier.skill_changed(&r, true).await, 0);
    assert!(rig.discord.sent().is_empty());
    assert!(rig.line.sent().is_empty());

    // With a second owner, only that one hears of it.
    let rig = Rig::new().await;
    let r = rig.change_in_chat(discord_dm_actor(OWNER)).await;
    assert_eq!(rig.notifier.skill_changed(&r, true).await, 1);
    let sent = rig.discord.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, discord_dm(OWNER2));
    assert!(
        sent[0].1.contains("Discord direct message"),
        "{}",
        sent[0].1
    );
}

#[tokio::test]
async fn failed_notices_do_not_touch_the_change() {
    // spec agent-skills「通知失敗」
    let rig = Rig::with(false, false, true).await;
    let r = rig
        .change_in_chat(line_group_actor(ADMIN, TenantRole::Admin))
        .await;
    assert_eq!(rig.notifier.skill_changed(&r, false).await, 0);
    let skill = rig
        .store
        .tenant(rig.tenant)
        .skill_by_name(rig.agent.key, "口語對照表")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skill.body, "老樣子 = A 款 12 箱");
    let revs = rig
        .store
        .tenant(rig.tenant)
        .skill_revisions(rig.agent.key, skill.id)
        .await
        .unwrap();
    assert_eq!(revs[0].id, r.id);

    // A failing Discord still lets the LINE push through.
    let rig = Rig::new().await;
    *rig.discord.fail.lock().unwrap() = true;
    rig.link_line(OWNER2, "Uowner2").await;
    let r = rig
        .change_in_chat(line_group_actor(ADMIN, TenantRole::Admin))
        .await;
    assert_eq!(rig.notifier.skill_changed(&r, false).await, 1);
    assert_eq!(rig.line.sent()[0].0, conversation("line", "dm", OWNER2));
}

#[tokio::test]
async fn notices_without_a_console_url_still_go_out() {
    let rig = Rig::new().await;
    let notifier = SkillNotifier::new(
        rig.store.clone(),
        Arc::new(
            AgentDirectory::load(
                rig.store.clone(),
                DirectoryConfig {
                    data_dir: rig._dir.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        ),
        Arc::new(Channels {
            discord: Some(rig.discord.clone()),
            line: None,
        }),
    );
    let r = rig
        .change_in_chat(line_group_actor(ADMIN, TenantRole::Admin))
        .await;
    assert_eq!(notifier.skill_changed(&r, false).await, 2);
    let text = &rig.discord.sent()[0].1;
    assert!(!text.contains("https://"), "{text}");
    assert!(text.contains("in the console."), "{text}");
}

/// A guest of an `auto` LINE group (line-group-skill-edit-mode D3).
fn line_group_guest(user: &str) -> SkillChangeActor {
    SkillChangeActor::chat_guest(
        user,
        Some("小明".into()),
        SkillChatSource {
            channel_kind: "line".into(),
            guild_id: None,
            channel_id: Some(group()),
            thread_id: Some(group()),
            run_id: "run-3".into(),
            source_excerpt: Some("記住：說「老樣子」就是指 A 款 12 箱".into()),
        },
    )
}

#[tokio::test]
async fn a_guest_change_is_sent_to_every_owner_marked_as_not_a_member() {
    // line-group-skill-edit-mode 2.3: every owner hears of a change by a
    // non-member, who is marked as such (zh and en).
    let rig = Rig::new().await;
    rig.claim_group(&group(), "Family").await;
    rig.link_line(OWNER2, "Uowner2").await;
    let r = rig.change_in_chat(line_group_guest("line:Uguest")).await;
    assert_eq!(r.actor_id, "line:Uguest");
    assert_eq!(r.actor_role, None);
    assert_eq!(rig.notifier.skill_changed(&r, false).await, 3);

    let discord = rig.discord.sent();
    let targets: Vec<_> = discord.iter().map(|s| s.0.clone()).collect();
    assert_eq!(targets, vec![discord_dm(OWNER), discord_dm(OWNER2)]);
    let line = rig.line.sent();
    assert_eq!(line.len(), 1, "{line:?}");
    assert_eq!(line[0].0, conversation("line", "dm", OWNER2));

    let text = &discord[0].1;
    for needle in [
        "小明 (line:Uguest)（非工作區成員） 在聊天中修改了技能「口語對照表」",
        "小明 (line:Uguest) (not a workspace member) updated skill \"口語對照表\"",
        "By: 小明 (line:Uguest), group member (not a workspace member), LINE group \"Family\"",
        "+ 老樣子 = A 款 12 箱",
        &rig.history_url(&r),
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    assert!(!text.contains(", owner"), "{text}");
    assert!(!text.contains(", admin"), "{text}");
    assert_eq!(discord[1].1, *text);
    assert_eq!(line[0].1, *text);
}

#[tokio::test]
async fn member_notices_carry_no_guest_marking() {
    let rig = Rig::new().await;
    let r = rig
        .change_in_chat(line_group_actor(ADMIN, TenantRole::Admin))
        .await;
    rig.notifier.skill_changed(&r, false).await;
    let text = &rig.discord.sent()[0].1;
    assert!(!text.contains("非工作區成員"), "{text}");
    assert!(!text.contains("not a workspace member"), "{text}");
}

// ----- console-line-login: notices go to the owner's identities ----------------

#[tokio::test]
async fn an_owner_with_only_line_gets_only_a_line_notice() {
    // spec agent-skills「技能變更的通知」scenario「只綁定 LINE 的 owner」, and
    // user-accounts「帳號 id 不是通道位址」: OWNER2's person id is still the
    // Discord id 1002, but with Discord unbound nothing goes to Discord.
    let rig = Rig::new().await;
    rig.link_line(OWNER2, "Uowner2").await;
    let owner2 = agents_store::PersonId::from_stored(OWNER2);
    assert_eq!(
        rig.store
            .accounts()
            .unbind_identity(&owner2, agents_store::IdentityKind::Discord)
            .await
            .unwrap(),
        agents_store::UnbindOutcome::Unbound
    );
    let r = rig.change_in_chat(discord_dm_actor(ADMIN)).await;
    rig.notifier.skill_changed(&r, false).await;

    let discord: Vec<_> = rig.discord.sent().into_iter().map(|s| s.0).collect();
    assert_eq!(
        discord,
        vec![discord_dm(OWNER)],
        "no Discord DM to {OWNER2}"
    );
    let line: Vec<_> = rig.line.sent().into_iter().map(|s| s.0).collect();
    assert_eq!(line, vec![conversation("line", "dm", OWNER2)]);
}

#[tokio::test]
async fn a_discord_notice_goes_to_the_bound_discord_id_not_the_person_id() {
    // user-accounts「帳號 id 不是通道位址」: an owner who started with LINE
    // (person `p_…`) and bound Discord 9999 later is messaged at 9999.
    let rig = Rig::with(true, true, false).await;
    let accounts = rig.store.accounts();
    let person = accounts
        .sign_in(
            &agents_store::IdentityProfile {
                kind: agents_store::IdentityKind::Line,
                ext_id: "Ulineowner".into(),
                display_name: "Fang".into(),
                username: String::new(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .person;
    assert!(person.as_str().starts_with("p_"));
    rig.store
        .tenant(rig.tenant)
        .add_member(person.as_str(), TenantRole::Owner)
        .await
        .unwrap();
    accounts
        .bind_identity(
            &person,
            &agents_store::IdentityProfile {
                kind: agents_store::IdentityKind::Discord,
                ext_id: "9999".into(),
                display_name: "Fang".into(),
                username: "fang".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    let r = rig.change_in_chat(discord_dm_actor(ADMIN)).await;
    rig.notifier.skill_changed(&r, false).await;

    let discord: Vec<_> = rig.discord.sent().into_iter().map(|s| s.0).collect();
    assert!(discord.contains(&discord_dm("9999")), "{discord:?}");
    assert!(
        !discord.contains(&discord_dm(person.as_str())),
        "the person id is never a Discord address: {discord:?}"
    );
    // Their LINE 1:1 is the person's chat (the adapter finds the LINE id).
    let line: Vec<_> = rig.line.sent().into_iter().map(|s| s.0).collect();
    assert_eq!(line, vec![conversation("line", "dm", person.as_str())]);
}
