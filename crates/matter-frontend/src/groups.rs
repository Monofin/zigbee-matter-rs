//! Matter group membership belongs to each fabric. Zigbee group identifiers are
//! never used for this table: a Matter group invoke reaches normal endpoint handlers.
use crate::{Samples, groups_core};
use rs_matter::{
    Matter,
    dm::{
        Cluster, Dataver, InvokeContext, ReadContext,
        clusters::{groups, identify::IdentifyStatus},
    },
    error::Error,
    tlv::TLVBuilderParent,
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::sync::watch;

pub(crate) struct Groups<'a> {
    pub scenes: Rc<crate::scenes_core::ScenesState<128>>,
    pub matter: &'a Matter<'a>,
    pub version: Dataver,
    pub input: watch::Receiver<Samples>,
    pub freshness: Duration,
}

struct Identifying(bool);
impl IdentifyStatus for Identifying {
    fn is_identifying(&self) -> bool {
        self.0
    }
}
impl Groups<'_> {
    fn handler(&self) -> groups_core::GroupsHandler<'_> {
        groups_core::GroupsHandler::new(Dataver::new(self.version.get()), self.matter)
    }
    fn identifying(&self, endpoint: u16) -> bool {
        let input = self.input.borrow();
        let Some(sample) = input.get(&(endpoint, 3, 0)) else {
            return false;
        };
        let Some(seconds) = sample.value.and_then(|v| u16::try_from(v).ok()) else {
            return false;
        };
        let age = Instant::now().saturating_duration_since(sample.received);
        age < self.freshness && age < Duration::from_secs(u64::from(seconds))
    }
}
impl groups::ClusterHandler for Groups<'_> {
    const CLUSTER: Cluster<'static> = groups_core::GroupsHandler::CLUSTER;
    fn dataver(&self) -> u32 {
        self.version.get()
    }
    fn dataver_changed(&self) {
        self.version.changed();
    }
    fn name_support(&self, ctx: impl ReadContext) -> Result<groups::NameSupportBitmap, Error> {
        self.handler().name_support(ctx)
    }
    fn handle_add_group<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: groups::AddGroupRequest<'_>,
        response: groups::AddGroupResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.handler().handle_add_group(ctx, request, response)
    }
    fn handle_view_group<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: groups::ViewGroupRequest<'_>,
        response: groups::ViewGroupResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.handler().handle_view_group(ctx, request, response)
    }
    fn handle_get_group_membership<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: groups::GetGroupMembershipRequest<'_>,
        response: groups::GetGroupMembershipResponseBuilder<P>,
    ) -> Result<P, Error> {
        self.handler()
            .handle_get_group_membership(ctx, request, response)
    }
    fn handle_remove_group<P: TLVBuilderParent>(
        &self,
        ctx: impl InvokeContext,
        request: groups::RemoveGroupRequest<'_>,
        response: groups::RemoveGroupResponseBuilder<P>,
    ) -> Result<P, Error> {
        let group = request.group_id()?;
        if group != 0 {
            let fabric = rs_matter::acl::Accessor::for_operation(&ctx, self.matter)?.fab_idx()?;
            self.scenes
                .remove_groups(&ctx, fabric, ctx.cmd().endpoint_id, Some(group))?;
        }
        self.handler().handle_remove_group(ctx, request, response)
    }
    fn handle_remove_all_groups(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        let fabric = rs_matter::acl::Accessor::for_operation(&ctx, self.matter)?.fab_idx()?;
        self.scenes
            .remove_groups(&ctx, fabric, ctx.cmd().endpoint_id, None)?;
        self.handler().handle_remove_all_groups(ctx)
    }
    fn handle_add_group_if_identifying(
        &self,
        ctx: impl InvokeContext,
        request: groups::AddGroupIfIdentifyingRequest<'_>,
    ) -> Result<(), Error> {
        let identifying = Identifying(self.identifying(ctx.cmd().endpoint_id));
        groups_core::GroupsHandler::new_with_identify(
            Dataver::new(self.version.get()),
            self.matter,
            &identifying,
        )
        .handle_add_group_if_identifying(ctx, request)
    }
}
