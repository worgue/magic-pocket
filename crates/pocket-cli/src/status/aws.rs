//! AWS / HTTP から今の状態を取り、status を決める ([`Evaluator`] の本番実装)。
//!
//! 呼ぶ API はすべて読み取り。Python 版との違い:
//! - 同じ stack を何度も describe しない (resource ごとに 1 回。結果は使い回す)
//! - 削除予約中の pocket managed secret を復元しない (無いものとして扱う)
//! - 「存在しない」に当たる error だけを NOEXIST にする (権限不足・throttling は止める)
//! - stack が COMPLETED のときだけ、template の描画に要る外部の値を取りに行く

use std::collections::{BTreeMap, HashMap};

use anyhow::{anyhow, bail, Result};
use magic_pocket_settings::context::{
    CloudFrontContext, ContainerContext, Context, DsqlContext, HostedZone, InboundContext,
    InboundDomainContext, RdsContext, S3Context, SecretsContext, VpcContext,
};
use magic_pocket_settings::model::{PasswordStrategy, StoreType};
use serde_json::{Map, Value as Json};

use super::alerts::{self, Subscription};
use super::container::{self as container_status, HandlerState};
use super::inbound::{self as inbound_rules, ActiveRuleSet};
use super::orphans::{self, Lookups};
use super::rds::{self as rds_status, ClusterPhase, ClusterState};
use super::report::Evaluator;
use super::resource::Resource;
use super::sink::Sink;
use super::{dsql as dsql_status, s3 as s3_status};
use crate::aws_util::{has_code, sdk_error, Sdk};
use crate::deploy::backup::AwsBackup;
use crate::deploy::secret_store::{read_managed, ManagedSecrets};
use crate::deploy::template_secrets;
use crate::stack::cloudfront::{self, CloudFrontInputs};
use crate::stack::container::{self, ContainerInputs, RdsState};
use crate::stack::ops::{
    cfn_status, stack_outputs, stack_status, CfnClient, ResourceStatus, StackApi, StackDescription,
    StackOutput,
};
use crate::stack::{inbound, vpc, StackOutputs, StackTemplate};

const EDGE_REGION: &str = "us-east-1";

pub struct AwsEvaluator<'a> {
    ctx: &'a Context,
    sdk: Sdk,
    /// (region, stack 名) → describe の結果
    stacks: HashMap<(String, String), Option<StackDescription>>,
    /// pocket_key → managed secret (store に無ければ `None`)
    secrets: HashMap<String, Option<ManagedSecrets>>,
    hosted_zones: Option<Vec<HostedZone>>,
}

impl<'a> AwsEvaluator<'a> {
    pub fn new(ctx: &'a Context, sdk: Sdk) -> Self {
        Self {
            ctx,
            sdk,
            stacks: HashMap::new(),
            secrets: HashMap::new(),
            hosted_zones: None,
        }
    }

    // ---- stack ----

    pub(crate) async fn describe(
        &mut self,
        region: &str,
        name: &str,
    ) -> Result<Option<StackDescription>> {
        let key = (region.to_string(), name.to_string());
        if let Some(found) = self.stacks.get(&key) {
            return Ok(found.clone());
        }
        let description = CfnClient::new(&self.sdk, region).describe(name).await?;
        self.stacks.insert(key, description.clone());
        Ok(description)
    }

    async fn outputs(&mut self, region: &str, name: &str) -> Result<Option<StackOutputs>> {
        let description = self.describe(region, name).await?;
        Ok(stack_outputs(description.as_ref()))
    }

    // ---- pocket managed secret ----

    /// store view の managed secret を読む (読むだけ。無ければ `None`)
    pub(crate) async fn managed_secrets(
        &mut self,
        view: &SecretsContext,
    ) -> Result<Option<ManagedSecrets>> {
        if let Some(found) = self.secrets.get(&view.pocket_key) {
            return Ok(found.clone());
        }
        let secrets = read_managed(&self.sdk, view, false).await?;
        self.secrets
            .insert(view.pocket_key.clone(), secrets.clone());
        Ok(secrets)
    }

    /// managed secret の key を持つ store view (shared → 名前順の container)。
    /// Python の `Context.managed_secret_view`
    fn managed_secret_view(&self, key: &str) -> Option<&'a SecretsContext> {
        template_secrets::managed_secret_view(self.ctx, key)
    }

    // ---- stack 系の resource ----

    async fn acm(&mut self, cf: &CloudFrontContext) -> Result<ResourceStatus> {
        let name = cloudfront::acm_stack_name(cf);
        let description = self.describe(EDGE_REGION, &name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        stack_status(description.as_ref(), &cloudfront::acm_stack(cf)?)
    }

    async fn waf(&mut self, cf: &CloudFrontContext, sink: &mut dyn Sink) -> Result<ResourceStatus> {
        let name = cloudfront::waf_stack_name(cf);
        let description = self.describe(EDGE_REGION, &name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        let template = self.waf_template(cf, sink).await?;
        stack_status(description.as_ref(), &template)
    }

    /// WAF の template (allow secret の値を store から読んで描く)
    pub(crate) async fn waf_template(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<StackTemplate> {
        let keys: &[String] = cf
            .waf
            .as_ref()
            .map(|waf| waf.header_secret_keys.as_slice())
            .unwrap_or_default();
        let mut values = BTreeMap::new();
        if !keys.is_empty() {
            match self.ctx.secrets.as_ref() {
                None => sink.warning("container secrets is not configured."),
                Some(view) => {
                    let secrets = self.managed_secrets(view).await?.unwrap_or_default();
                    values = template_secrets::waf_allow_secret_values(keys, &secrets);
                }
            }
        }
        cloudfront::waf_stack(cf, &values)
    }

    async fn keys(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<ResourceStatus> {
        let name = cloudfront::keys_stack_name(cf);
        let description = self.describe(&cf.region, &name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        let template = self.keys_template(cf, sink).await?;
        stack_status(description.as_ref(), &template)
    }

    /// signing key の template (公開鍵を managed secret から読んで描く)
    pub(crate) async fn keys_template(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<StackTemplate> {
        let pem = self.signing_public_key_pem(cf, sink).await?;
        cloudfront::keys_stack(cf, &pem)
    }

    /// managed secret から署名用の公開鍵 (PEM) を読む。無ければ空文字
    async fn signing_public_key_pem(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<String> {
        let Some(key) = cf.signing_key.as_deref().filter(|k| !k.is_empty()) else {
            return Ok(String::new());
        };
        let Some(view) = self.managed_secret_view(key) else {
            sink.warning("container secrets is not configured.");
            return Ok(String::new());
        };
        let secrets = self.managed_secrets(view).await?.unwrap_or_default();
        template_secrets::signing_public_key_pem(key, &secrets, sink)
    }

    async fn cloudfront(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<ResourceStatus> {
        let name = cloudfront::cloudfront_stack_name(cf);
        let description = self.describe(&cf.region, &name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        let template = self.cloudfront_template(cf, sink).await?;
        stack_status(description.as_ref(), &template)
    }

    /// CloudFront の template (ACM・WAF の output と origin verify の secret を引いて描く)
    pub(crate) async fn cloudfront_template(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<StackTemplate> {
        self.warn_kvs_secrets(cf, sink).await?;
        let origin_verify_secret = self.origin_verify_secret(cf, sink).await?;
        let acm_output = match cf.domain.as_deref().filter(|d| !d.is_empty()) {
            Some(_) => {
                self.outputs(EDGE_REGION, &cloudfront::acm_stack_name(cf))
                    .await?
            }
            None => None,
        };
        let waf_output = match cf.waf.as_ref() {
            Some(_) => {
                self.outputs(EDGE_REGION, &cloudfront::waf_stack_name(cf))
                    .await?
            }
            None => None,
        };
        let inputs = CloudFrontInputs {
            acm_output,
            waf_output,
            origin_verify_secret,
        };
        cloudfront::cloudfront_stack(cf, &inputs)
    }

    /// token_secret / basic_auth は template には入らない (deploy 後に KVS へ書く) が、
    /// store に無い・形が違うときの警告は Python 版と同じく status でも出す
    async fn warn_kvs_secrets(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<()> {
        if let Some(key) = cf.token_secret.as_deref().filter(|k| !k.is_empty()) {
            if let Some(view) = self.managed_secret_view(key) {
                let secrets = self.managed_secrets(view).await?.unwrap_or_default();
                template_secrets::token_secret_value(key, &secrets, sink);
            }
        }
        if let Some(key) = cf.basic_auth.as_deref().filter(|k| !k.is_empty()) {
            if let Some(view) = self.managed_secret_view(key) {
                let secrets = self.managed_secrets(view).await?.unwrap_or_default();
                template_secrets::basic_auth_expected(key, &secrets, sink);
            }
        }
        Ok(())
    }

    async fn origin_verify_secret(
        &mut self,
        cf: &CloudFrontContext,
        sink: &mut dyn Sink,
    ) -> Result<String> {
        let Some(view) = template_secrets::cloudfront_origin_verify_view(self.ctx, cf) else {
            return Ok(String::new());
        };
        let secrets = self.managed_secrets(view).await?.unwrap_or_default();
        Ok(template_secrets::origin_verify_secret(&secrets, sink))
    }

    async fn vpc(&mut self, v: &VpcContext) -> Result<ResourceStatus> {
        let name = vpc::stack_name(v);
        let description = self.describe(&v.region, &name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        let template = self.vpc_template(v).await?;
        stack_status(description.as_ref(), &template)
    }

    /// VPC の template (EFS の filesystem id を引いて描く)
    pub(crate) async fn vpc_template(&self, v: &VpcContext) -> Result<StackTemplate> {
        vpc_template(&self.sdk, v).await
    }

    async fn inbound_domain(
        &mut self,
        domain: &InboundDomainContext,
        sink: &mut dyn Sink,
    ) -> Result<ResourceStatus> {
        let description = self.describe(&domain.region, &domain.stack_name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        let stack = self.inbound_domain_template(domain, sink).await?;
        stack_status(description.as_ref(), &stack)
    }

    /// 受信ドメインの template (manage_dns なら hosted zone を引いて描く)
    pub(crate) async fn inbound_domain_template(
        &mut self,
        domain: &InboundDomainContext,
        sink: &mut dyn Sink,
    ) -> Result<StackTemplate> {
        let zone = if domain.manage_dns {
            Some(
                self.hosted_zone_id(
                    &domain.domain,
                    domain.hosted_zone_id_override.as_deref(),
                    sink,
                )
                .await?,
            )
        } else {
            None
        };
        Ok(inbound::inbound_domain_stack(domain, zone.as_deref()))
    }

    /// domain の hosted zone の id (override があればそれ。無ければ Route53 から探す)
    async fn hosted_zone_id(
        &mut self,
        domain: &str,
        override_id: Option<&str>,
        sink: &mut dyn Sink,
    ) -> Result<String> {
        if let Some(id) = override_id.filter(|id| !id.is_empty()) {
            return Ok(id.to_string());
        }
        sink.log(&format!("Searching hostedzone_id from domain: {domain}"));
        if self.hosted_zones.is_none() {
            let client = self.sdk.default_client::<aws_sdk_route53::Client>();
            let response = client
                .list_hosted_zones()
                .send()
                .await
                .map_err(|e| sdk_error("route53 list_hosted_zones", &e))?;
            if response.is_truncated() {
                bail!("Route53 hosted zone list is truncated. Please set hosted_zone_id.");
            }
            self.hosted_zones = Some(
                response
                    .hosted_zones()
                    .iter()
                    .map(|zone| HostedZone {
                        name: zone.name().to_string(),
                        id: zone.id().to_string(),
                    })
                    .collect(),
            );
        }
        let zones = self.hosted_zones.as_deref().unwrap_or_default();
        let Some(zone) = find_hosted_zone(zones, domain) else {
            bail!(
                "No route53 hosted zone for the domain. [{domain}]\n\
                 Check your route53 hosted zone or set hosted_zone_id in pocket.toml"
            );
        };
        let id = zone.id.get("/hostedzone/".len()..).unwrap_or_default();
        sink.log("Found hostedzone");
        sink.log(&format!("  Name: {}", zone.name));
        sink.log(&format!("  Id: {id}"));
        Ok(id.to_string())
    }

    async fn inbound(&mut self, inlet: &InboundContext) -> Result<ResourceStatus> {
        let description = self.describe(&inlet.region, &inlet.resource_name).await?;
        if cfn_status(description.as_ref())? != ResourceStatus::Completed {
            return cfn_status(description.as_ref());
        }
        let stack = self.inbound_template(inlet).await?;
        stack_status(description.as_ref(), &stack)
    }

    /// 受信口の template (active set と既存の binding を照会して描く)
    pub(crate) async fn inbound_template(
        &mut self,
        inlet: &InboundContext,
    ) -> Result<StackTemplate> {
        let description = self.describe(&inlet.region, &inlet.resource_name).await?;
        let active = self.active_rule_set(&inlet.region).await?;
        let outputs = stack_outputs(description.as_ref());
        let (rule_set, after) = inbound_rules::resolve_rules(&active, inlet, outputs.as_ref())?;
        Ok(inbound::inbound_stack(inlet, &rule_set, after.as_deref()))
    }

    async fn active_rule_set(&self, region: &str) -> Result<ActiveRuleSet> {
        crate::deploy::inbound::active_rule_set(&self.sdk, region).await
    }

    // ---- container ----

    async fn container(
        &mut self,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<ResourceStatus> {
        let lambda = self.sdk.client::<aws_sdk_lambda::Client>(&c.region);
        let mut handlers = Vec::new();
        for handler in c.handlers.values() {
            handlers.push(handler_state(&lambda, &handler.function_name).await?);
        }
        let mut handler_statuses = Vec::new();
        for handler in &handlers {
            handler_statuses.push(container_status::handler_status(handler)?);
        }
        let name = container::stack_name(c);
        let description = self.describe(&c.region, &name).await?;
        let mut stack = cfn_status(description.as_ref())?;
        // template の描画と image の照合で、同じ 1 回の照会の digest を使う
        let mut image_hash = None;
        if stack == ResourceStatus::Completed {
            let hash = self.image_hash(c).await?;
            let template = self
                .container_template_for_image(c, hash.as_deref(), sink)
                .await?;
            stack = stack_status(description.as_ref(), &template)?;
            image_hash = Some(hash);
        }
        if let Some(status) = container_status::status_before_image(&handler_statuses, stack) {
            return Ok(status);
        }
        let image_hash = match image_hash {
            Some(hash) => hash,
            None => self.image_hash(c).await?,
        };
        Ok(container_status::image_status(
            &handlers,
            image_hash.as_deref(),
        ))
    }

    /// container の template (ECR の今の image の digest を引いて描く)
    pub(crate) async fn container_template(
        &mut self,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<StackTemplate> {
        let image_hash = self.image_hash(c).await?;
        self.container_template_for_image(c, image_hash.as_deref(), sink)
            .await
    }

    /// container の template (RDS / DSQL / VPC の実体と origin verify の secret を引いて描く)。
    /// `image_hash` は [`Self::image_hash`] の結果 (`None` なら `ImageUri` を tag で描く)
    pub(crate) async fn container_template_for_image(
        &mut self,
        c: &ContainerContext,
        image_hash: Option<&str>,
        sink: &mut dyn Sink,
    ) -> Result<StackTemplate> {
        let origin_verify_sha256 = self.origin_verify_sha256(c, sink).await?;
        let rds = self.ctx.rds.as_ref().filter(|_| c.vpc.is_some());
        let rds_state = match rds.filter(|rds| rds.managed) {
            Some(rds) => self.rds_state_for_container(rds).await?,
            None => RdsState::default(),
        };
        let dsql_identifier = match self.ctx.dsql.as_ref() {
            Some(dsql) => self
                .dsql_cluster(dsql)
                .await?
                .map(|(identifier, _)| identifier),
            None => None,
        };
        let vpc_output = match c.vpc.as_ref().filter(|v| !v.manage) {
            Some(v) => self.outputs(&v.region, &vpc::stack_name(v)).await?,
            None => None,
        };
        let inputs = ContainerInputs {
            rds: rds_state,
            dsql_identifier,
            vpc_output,
            origin_verify_sha256,
            image_digest: image_hash.map(|hash| format!("sha256:{hash}")),
        };
        container::container_stack(
            c,
            self.ctx.rds.as_ref(),
            self.ctx.dsql.as_ref(),
            self.ctx.scheduler.get(&c.name),
            &inputs,
        )
    }

    /// authorizer の Lambda に渡す、origin verify の secret の sha256。
    /// authorizer を付ける handler があるのに secret が store に無ければ、警告して空文字
    /// (どの header の値とも一致しないので、認可は通らない。deploy は書き込む前に止める)
    async fn origin_verify_sha256(
        &mut self,
        c: &ContainerContext,
        sink: &mut dyn Sink,
    ) -> Result<String> {
        if !c.use_origin_verify {
            return Ok(String::new());
        }
        let secrets = match template_secrets::container_origin_verify_view(self.ctx, c) {
            Some(view) => self.managed_secrets(view).await?.unwrap_or_default(),
            None => ManagedSecrets::new(),
        };
        Ok(
            template_secrets::origin_verify_sha256(&secrets).unwrap_or_else(|| {
                template_secrets::origin_verify_secret(&secrets, sink);
                String::new()
            }),
        )
    }

    /// ECR の `:<stage>` tag の image の digest (repository か image が無ければ `None`)
    pub(crate) async fn image_hash(&self, c: &ContainerContext) -> Result<Option<String>> {
        let client = self.sdk.client::<aws_sdk_ecr::Client>(&c.region);
        let response = client
            .describe_images()
            .repository_name(&c.ecr_name)
            .image_ids(
                aws_sdk_ecr::types::ImageIdentifier::builder()
                    .image_tag(&c.stage)
                    .build(),
            )
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(e)
                if has_code(
                    &e,
                    &["RepositoryNotFoundException", "ImageNotFoundException"],
                ) =>
            {
                return Ok(None)
            }
            Err(e) => return Err(sdk_error("ecr describe_images", &e)),
        };
        let digest = response
            .image_details()
            .first()
            .and_then(|detail| detail.image_digest());
        container_status::image_hash(digest)
    }

    // ---- RDS ----

    pub(crate) async fn rds_cluster(&self, rds: &RdsContext) -> Result<Option<ClusterState>> {
        self.rds_cluster_by_id(&rds.region, &rds.cluster_identifier)
            .await
    }

    async fn rds_cluster_by_id(
        &self,
        region: &str,
        identifier: &str,
    ) -> Result<Option<ClusterState>> {
        let client = self.sdk.client::<aws_sdk_rds::Client>(region);
        let response = client
            .describe_db_clusters()
            .db_cluster_identifier(identifier)
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(e) if has_code(&e, &["DBClusterNotFoundFault"]) => return Ok(None),
            Err(e) => return Err(sdk_error("rds describe_db_clusters", &e)),
        };
        Ok(response
            .db_clusters()
            .first()
            .map(rds_status::cluster_state))
    }

    /// static のパスワードを入れた secret (Secrets Manager) の ARN。無ければ `None`
    async fn static_secret_arn(&self, rds: &RdsContext) -> Result<Option<String>> {
        let client = self
            .sdk
            .client::<aws_sdk_secretsmanager::Client>(&rds.region);
        let response = client
            .describe_secret()
            .secret_id(&rds.credentials_secret_name)
            .send()
            .await;
        match response {
            Ok(response) => Ok(response.arn().map(str::to_string)),
            Err(e) if has_code(&e, &["ResourceNotFoundException"]) => Ok(None),
            Err(e) => Err(sdk_error("secretsmanager describe_secret", &e)),
        }
    }

    /// 接続情報の secret の ARN (Python の `Rds.master_user_secret_arn`)
    async fn master_user_secret_arn(
        &self,
        rds: &RdsContext,
        cluster: Option<&ClusterState>,
    ) -> Result<Option<String>> {
        if rds.password_strategy == PasswordStrategy::Static {
            // secret_store = ssm のときは Secrets Manager に secret を作らない
            if rds.secret_store != StoreType::Sm {
                return Ok(None);
            }
            return self.static_secret_arn(rds).await;
        }
        Ok(cluster.and_then(|c| c.master_user_secret_arn.clone()))
    }

    async fn rds_state_for_container(&self, rds: &RdsContext) -> Result<RdsState> {
        let security_group_id = crate::ec2::security_group_id(
            &self.sdk.signing_config(&rds.region),
            &rds.security_group_name,
        )
        .await?;
        let cluster = self.rds_cluster(rds).await?;
        let is_static = rds.password_strategy == PasswordStrategy::Static;
        let static_secret_arn = if is_static && rds.secret_store == StoreType::Sm {
            self.static_secret_arn(rds).await?
        } else {
            None
        };
        Ok(RdsState {
            security_group_id,
            endpoint: cluster.as_ref().and_then(|c| c.endpoint.clone()),
            port: cluster.as_ref().and_then(|c| c.port),
            master_user_secret_arn: cluster.and_then(|c| c.master_user_secret_arn),
            static_secret_arn,
        })
    }

    async fn rds(&self, rds: &RdsContext) -> Result<ResourceStatus> {
        if !rds.managed {
            return Ok(ResourceStatus::Completed);
        }
        let Some(cluster) = self.rds_cluster(rds).await? else {
            return Ok(ResourceStatus::NoExist);
        };
        match rds_status::cluster_phase(&cluster.status) {
            ClusterPhase::Failed => return Ok(ResourceStatus::Failed),
            ClusterPhase::Progress => return Ok(ResourceStatus::Progress),
            ClusterPhase::Available => {}
        }
        if !rds_status::scaling_matches(rds, &cluster)
            || !rds_status::backup_retention_matches(rds, &cluster)
            || !self.password_state_matches(rds, &cluster).await?
            || !self.rotation_matches(rds, &cluster).await?
        {
            return Ok(ResourceStatus::RequireUpdate);
        }
        Ok(ResourceStatus::Completed)
    }

    /// パスワードの管理方式 (AWS 管理か static か) と、static のときの置き場が望みどおりか
    async fn password_state_matches(
        &self,
        rds: &RdsContext,
        cluster: &ClusterState,
    ) -> Result<bool> {
        if rds.password_strategy == PasswordStrategy::AwsManaged {
            return Ok(cluster.has_master_user_secret);
        }
        if cluster.has_master_user_secret {
            return Ok(false);
        }
        if rds.secret_store == StoreType::Ssm {
            let client = self.sdk.client::<aws_sdk_ssm::Client>(&rds.region);
            let response = client
                .get_parameter()
                .name(&rds.credentials_secret_name)
                .send()
                .await;
            return match response {
                Ok(_) => Ok(true),
                Err(e) if has_code(&e, &["ParameterNotFound"]) => Ok(false),
                Err(e) => Err(sdk_error("ssm get_parameter", &e)),
            };
        }
        Ok(self.static_secret_arn(rds).await?.is_some())
    }

    async fn rotation_matches(&self, rds: &RdsContext, cluster: &ClusterState) -> Result<bool> {
        let Some(desired) = rds_status::desired_rotation(rds) else {
            return Ok(true);
        };
        let Some(arn) = self.master_user_secret_arn(rds, Some(cluster)).await? else {
            return Ok(true);
        };
        let client = self
            .sdk
            .client::<aws_sdk_secretsmanager::Client>(&rds.region);
        let response = client
            .describe_secret()
            .secret_id(&arn)
            .send()
            .await
            .map_err(|e| sdk_error("secretsmanager describe_secret", &e))?;
        let mut current = Map::new();
        if let Some(rules) = response.rotation_rules() {
            if let Some(expression) = rules.schedule_expression() {
                current.insert("ScheduleExpression".to_string(), Json::from(expression));
            }
            if let Some(duration) = rules.duration() {
                current.insert("Duration".to_string(), Json::from(duration));
            }
        }
        Ok(rds_status::rotation_matches(&desired, &current))
    }

    // ---- DSQL ----

    /// Name タグが一致する最初の cluster の (identifier, 状態)。全ページを辿る
    pub(crate) async fn dsql_cluster(
        &self,
        dsql: &DsqlContext,
    ) -> Result<Option<(String, String)>> {
        let found = crate::deploy::dsql::find_cluster(&self.sdk, &dsql.region, &dsql.tag_name);
        Ok(found
            .await?
            .map(|cluster| (cluster.identifier, cluster.status)))
    }

    // ---- S3 ----

    async fn s3(&self, s3: &S3Context, sink: &mut dyn Sink) -> Result<ResourceStatus> {
        let client = self.sdk.client::<aws_sdk_s3::Client>(&s3.region);
        let bucket = s3.bucket_name.as_str();
        match client.head_bucket().bucket(bucket).send().await {
            Ok(_) => {}
            Err(e) if e.raw_response().is_some_and(|r| r.status().as_u16() == 404) => {
                return Ok(ResourceStatus::NoExist)
            }
            // 404 以外の応答 (403 など) は、他の account が同じ名前を使っている見込み
            Err(e) if e.raw_response().is_some() => {
                bail!("Bucket might be already used by other account. Try another bucket_prefix.")
            }
            Err(e) => return Err(sdk_error("s3 head_bucket", &e)),
        }
        let block = match client.get_public_access_block().bucket(bucket).send().await {
            Ok(response) => response.public_access_block_configuration,
            Err(e) if has_code(&e, &["NoSuchPublicAccessBlockConfiguration"]) => None,
            Err(e) => return Err(sdk_error("s3 get_public_access_block", &e)),
        };
        let blocked = block.is_some_and(|b| {
            b.block_public_acls == Some(true)
                && b.ignore_public_acls == Some(true)
                && b.block_public_policy == Some(true)
                && b.restrict_public_buckets == Some(true)
        });
        if !blocked {
            return Ok(ResourceStatus::RequireUpdate);
        }
        let desired_cors = s3_status::desired_cors(s3, &self.ctx.cloudfront, sink);
        let current_cors = match client.get_bucket_cors().bucket(bucket).send().await {
            Ok(response) => Some(s3_status::cors_rules_json(response.cors_rules())),
            Err(e) if has_code(&e, &["NoSuchCORSConfiguration"]) => None,
            Err(e) => return Err(sdk_error("s3 get_bucket_cors", &e)),
        };
        if desired_cors != current_cors {
            return Ok(ResourceStatus::RequireUpdate);
        }
        let versioning = client
            .get_bucket_versioning()
            .bucket(bucket)
            .send()
            .await
            .map_err(|e| sdk_error("s3 get_bucket_versioning", &e))?;
        let current = versioning.status().map(|status| status.as_str());
        if !s3_status::versioning_matches(s3, current) {
            return Ok(ResourceStatus::RequireUpdate);
        }
        let desired_lifecycle = s3_status::desired_lifecycle(s3);
        let current_lifecycle = match client
            .get_bucket_lifecycle_configuration()
            .bucket(bucket)
            .send()
            .await
        {
            Ok(response) => Some(s3_status::lifecycle_rules_json(response.rules())),
            Err(e) if has_code(&e, &["NoSuchLifecycleConfiguration"]) => None,
            Err(e) => return Err(sdk_error("s3 get_bucket_lifecycle_configuration", &e)),
        };
        if desired_lifecycle != current_lifecycle {
            return Ok(ResourceStatus::RequireUpdate);
        }
        Ok(ResourceStatus::Completed)
    }

    // ---- 末尾の情報 ----

    /// alert の宛先ごとの (宛先, topic の ARN, 購読の状態)
    async fn alert_states(&self) -> Result<Vec<(alerts::AlertTarget, String, &'static str)>> {
        let targets = alerts::targets(self.ctx);
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let identity = self
            .sdk
            .default_client::<aws_sdk_sts::Client>()
            .get_caller_identity()
            .send()
            .await
            .map_err(|e| sdk_error("sts get_caller_identity", &e))?;
        let account = identity.account().unwrap_or_default();
        let mut states = Vec::new();
        for target in targets {
            let client = self.sdk.client::<aws_sdk_sns::Client>(&target.region);
            let topic_arn = format!(
                "arn:aws:sns:{}:{account}:{}",
                target.region, target.topic_name
            );
            // Python 版と同じく先頭のページ (100 件) だけを見る
            let response = client
                .list_subscriptions_by_topic()
                .topic_arn(&topic_arn)
                .send()
                .await;
            let state = match response {
                Ok(response) => {
                    let subscriptions: Vec<Subscription> = response
                        .subscriptions()
                        .iter()
                        .map(|s| Subscription {
                            protocol: s.protocol().unwrap_or_default().to_string(),
                            endpoint: s.endpoint().unwrap_or_default().to_string(),
                            arn: s.subscription_arn().unwrap_or_default().to_string(),
                        })
                        .collect();
                    alerts::subscription_state(&subscriptions, &target.email)
                }
                Err(e) if has_code(&e, &["NotFound", "NotFoundException"]) => "NotCreated",
                Err(e) => return Err(sdk_error("sns list_subscriptions_by_topic", &e)),
            };
            states.push((target, topic_arn, state));
        }
        Ok(states)
    }

    async fn alert_lines(&self, sink: &mut dyn Sink) -> Result<()> {
        for (target, _, state) in self.alert_states().await? {
            let line = format!(
                "DLQ alert {} -> {}: {state}",
                target.topic_name, target.email
            );
            if state == "Confirmed" {
                sink.success(&line);
            } else {
                sink.warning(&line);
            }
        }
        Ok(())
    }

    /// 未確認の購読を警告する (deploy の最後。確認済みなら何も出さない)。
    ///
    /// 初回の deploy は宛先が確認メールを踏むまで必ず PendingConfirmation なので、
    /// エラーにはしない
    pub async fn alert_warnings(&self, sink: &mut dyn Sink) -> Result<()> {
        for (target, topic_arn, state) in self.alert_states().await? {
            if let Some(warning) = alerts::deploy_warning(&target, &topic_arn, state) {
                sink.warning(&warning);
            }
        }
        Ok(())
    }

    /// 宣言に無いのに残っている container の stack・RDS cluster・backup plan を警告する
    /// (status と deploy の最後。残っていなければ何も出さない)。
    ///
    /// 取得の error は警告にして続ける (検査のせいで status / deploy を失敗にしない)
    pub async fn orphan_warnings(&self, sink: &mut dyn Sink) -> Result<()> {
        let Some(targets) = orphans::targets(self.ctx)? else {
            return Ok(());
        };
        let region = targets.region.as_str();
        let stacks = CfnClient::new(&self.sdk, region).list_stacks().await;
        let rds_cluster_exists = match targets.rds_cluster.as_deref() {
            Some(id) => Some(
                self.rds_cluster_by_id(region, id)
                    .await
                    .map(|cluster| cluster.is_some()),
            ),
            None => None,
        };
        let backup_plan_names = if targets.backup_plans.is_empty() {
            None
        } else {
            let backup = AwsBackup {
                sdk: &self.sdk,
                region,
            };
            Some(backup.plan_names().await)
        };
        let lookups = Lookups {
            stacks,
            rds_cluster_exists,
            backup_plan_names,
        };
        for line in orphans::report(&self.ctx.stage, &targets, lookups) {
            sink.warning(&line);
        }
        Ok(())
    }

    pub async fn inbound_details(&mut self, sink: &mut dyn Sink) -> Result<()> {
        let ctx = self.ctx;
        for (name, inlet) in ctx.inbound.iter() {
            let description = self.describe(&inlet.region, &inlet.resource_name).await?;
            let Some(output) = stack_outputs(description.as_ref()) else {
                continue;
            };
            let value = |key: &str| {
                output.get(key).ok_or_else(|| {
                    anyhow!(
                        "inbound stack {} の output に {key} がありません",
                        inlet.resource_name
                    )
                })
            };
            sink.print(&format!(
                "inbound.{name}: rule set={} / bucket={}",
                value("RuleSet")?,
                value("Bucket")?
            ));
            let outputs = description.as_ref().map(|d| d.outputs.as_slice());
            for line in inbound_alarm_lines(outputs.unwrap_or_default()) {
                sink.print(&line);
            }
            let alert = &inlet.config.delivery_alert;
            if alert.enabled && alert.eventbridge {
                sink.print(
                    "  alarm作成済み。EventBridgeから外部通知先への接続・着信は未検証です。",
                );
            }
        }
        Ok(())
    }
}

/// inbound stack の output のうち alarm の ARN の行 (stack の Outputs の順)
fn inbound_alarm_lines(outputs: &[StackOutput]) -> Vec<String> {
    let mut lines = Vec::new();
    for output in outputs {
        // Python 版の output は OutputKey と Export 名の両方を key に持つ
        for key in [Some(&output.key), output.export_name.as_ref()] {
            if let Some(key) = key.filter(|key| key.ends_with("AlarmArn")) {
                lines.push(format!("  {key}: {}", output.value));
            }
        }
    }
    lines
}

/// VPC の template (EFS の filesystem id を引いて描く。Context が無くても使える)
pub(crate) async fn vpc_template(sdk: &Sdk, v: &VpcContext) -> Result<StackTemplate> {
    let efs_id = match v.efs.as_ref() {
        Some(efs) => efs_filesystem_id(sdk, &efs.region, &efs.name).await?,
        None => None,
    };
    vpc::vpc_stack(v, efs_id.as_deref())
}

/// Name タグが一致する EFS の id
async fn efs_filesystem_id(sdk: &Sdk, region: &str, name: &str) -> Result<Option<String>> {
    let client = sdk.client::<aws_sdk_efs::Client>(region);
    let response = client
        .describe_file_systems()
        .send()
        .await
        .map_err(|e| sdk_error("efs describe_file_systems", &e))?;
    if response.next_marker().is_some() {
        bail!("Your efs number is over 100. Please implement here.");
    }
    Ok(response
        .file_systems()
        .iter()
        .find(|fs| {
            fs.tags()
                .iter()
                .any(|tag| tag.key() == "Name" && tag.value() == name)
        })
        .map(|fs| fs.file_system_id().to_string()))
}

/// domain を含む hosted zone のうち、名前が最も長いもの
pub(crate) fn find_hosted_zone<'z>(
    zones: &'z [HostedZone],
    domain: &str,
) -> Option<&'z HostedZone> {
    let mut matched: Vec<&HostedZone> = zones
        .iter()
        .filter(|zone| {
            let name = zone.name.trim_matches('.');
            domain == name || domain.ends_with(&format!(".{name}"))
        })
        .collect();
    matched.sort_by_key(|zone| std::cmp::Reverse(zone.name.chars().count()));
    matched.first().copied()
}

/// `get_function` の結果。function が無ければ空 (NOEXIST)
async fn handler_state(
    client: &aws_sdk_lambda::Client,
    function_name: &str,
) -> Result<HandlerState> {
    let response = client
        .get_function()
        .function_name(function_name)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(e) if has_code(&e, &["ResourceNotFoundException"]) => {
            return Ok(HandlerState::default())
        }
        Err(e) => return Err(sdk_error("lambda get_function", &e)),
    };
    let configuration = response.configuration();
    Ok(HandlerState {
        last_update_status: configuration
            .and_then(|c| c.last_update_status())
            .map(|status| status.as_str().to_string()),
        code_sha256: configuration
            .and_then(|c| c.code_sha256())
            .map(str::to_string),
    })
}

impl Evaluator for AwsEvaluator<'_> {
    async fn status(
        &mut self,
        resource: &Resource<'_>,
        sink: &mut dyn Sink,
    ) -> Result<ResourceStatus> {
        let status = match resource {
            Resource::CloudFrontAcm(cf) => self.acm(cf).await?,
            Resource::CloudFrontWaf(cf) => self.waf(cf, sink).await?,
            Resource::InboundDomain(domain) => self.inbound_domain(domain, sink).await?,
            Resource::S3(s3) => self.s3(s3, sink).await?,
            Resource::Vpc(v) => self.vpc(v).await?,
            Resource::Dsql(dsql) => {
                let cluster = self.dsql_cluster(dsql).await?;
                dsql_status::cluster_status(
                    cluster
                        .as_ref()
                        .map(|(id, status)| (id.as_str(), status.as_str())),
                )?
            }
            Resource::Rds(rds) => self.rds(rds).await?,
            // backup は deploy のたびに冪等に適用するので、常に COMPLETED
            Resource::Backup(_) => ResourceStatus::Completed,
            Resource::CloudFrontKeys(cf) => self.keys(cf, sink).await?,
            Resource::Container(c) => self.container(c, sink).await?,
            Resource::Inbound(inlet) => self.inbound(inlet).await?,
            Resource::CloudFront(cf) => self.cloudfront(cf, sink).await?,
        };
        Ok(status)
    }

    async fn secrets_not_ready(&mut self, container: &ContainerContext) -> Result<usize> {
        let mut count = 0;
        for view in container.secrets_views() {
            // SSM の store は「まだ無い」状態を持たない (path の ARN を組むだけ)
            if view.managed.is_empty() || view.store != StoreType::Sm {
                continue;
            }
            if self.managed_secrets(view).await?.is_none() {
                count += 1;
            }
        }
        Ok(count)
    }

    async fn tail(&mut self, sink: &mut dyn Sink) -> Result<()> {
        self.alert_lines(sink).await?;
        self.inbound_details(sink).await?;
        self.orphan_warnings(sink).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str, id: &str) -> HostedZone {
        HostedZone {
            name: name.to_string(),
            id: format!("/hostedzone/{id}"),
        }
    }

    #[test]
    fn test_find_hosted_zone_prefers_longest_match() {
        let zones = [
            zone("example.com.", "A"),
            zone("mail.example.com.", "B"),
            zone("other.net.", "C"),
        ];
        assert_eq!(
            find_hosted_zone(&zones, "in.mail.example.com").unwrap().id,
            "/hostedzone/B"
        );
        assert_eq!(
            find_hosted_zone(&zones, "example.com").unwrap().id,
            "/hostedzone/A"
        );
        assert!(find_hosted_zone(&zones, "notexample.com").is_none());
    }

    #[test]
    fn test_inbound_alarm_lines_keep_output_order() {
        let output = |key: &str, value: &str| StackOutput {
            key: key.to_string(),
            value: value.to_string(),
            export_name: None,
        };
        let outputs = [
            output("Bucket", "b"),
            output("QueueAgeAlarmArn", "arn:2"),
            output("DeliveryDLQAlarmArn", "arn:1"),
            output("RuleSet", "r"),
        ];
        assert_eq!(
            inbound_alarm_lines(&outputs),
            ["  QueueAgeAlarmArn: arn:2", "  DeliveryDLQAlarmArn: arn:1"]
        );
    }

    /// CloudFront の secret header と container の authorizer の sha256 は、同じ store の値から
    /// 出る (専用の cloudfront は container store、宣言しない側は共有の store)
    #[tokio::test(flavor = "multi_thread")]
    async fn test_dedicated_origin_verify_pairs_header_and_authorizer() {
        use sha2::{Digest, Sha256};

        use crate::status::sink::Recorded;
        use crate::testing::cfn::FakeCfn;
        use crate::testing::mock_sdk;
        use crate::testing::secrets::FakeSecrets;

        let mut toml = String::from(
            "[general]\nregion = \"ap-northeast-1\"\nproject_name = \"iso\"\n\
             stages = [\"prod\"]\n\n[s3]\n",
        );
        for name in ["mcp", "api", "web"] {
            toml += &format!(
                "\n[container.{name}]\ndockerfile_path = \"Dockerfile\"\n\n\
                 [container.{name}.secrets]\nstore = \"ssm\"\n\n\
                 [container.{name}.handlers.wsgi]\ncommand = \"a.b\"\napigateway = {{}}\n\n\
                 [cloudfront.{name}]\ndedicated_origin_verify_secret = {}\n\
                 routes = [{{ is_default = true, type = \"lambda\", handler = \"{name}.wsgi\" }}]\n",
                name != "web"
            );
        }
        let ctx = crate::stack::testing::context_from_toml(&toml, "prod");
        let secrets = FakeSecrets::new();
        for (store, value) in [
            ("prod-iso-mcp-pocket", "of-mcp"),
            ("prod-iso-api-pocket", "of-api"),
            ("prod-iso-pocket", "of-shared"),
        ] {
            secrets.put_ssm(&format!("/{store}/POCKET_ORIGIN_VERIFY_SECRET"), value);
        }
        let mut rules = secrets.rules();
        rules.extend(FakeCfn::new().rules());
        let sdk = mock_sdk(&rules.iter().collect::<Vec<_>>());
        let mut evaluator = AwsEvaluator::new(&ctx, sdk);
        let mut sink = Recorded::default();
        for (name, value) in [("mcp", "of-mcp"), ("api", "of-api"), ("web", "of-shared")] {
            let cf = ctx.cloudfront.get(name).expect("cloudfront");
            let body = evaluator
                .cloudfront_template(cf, &mut sink)
                .await
                .expect("cloudfront")
                .body;
            assert!(
                body.contains(&format!("HeaderValue: \"{value}\"")),
                "{name}: {body}"
            );
            let c = ctx.container.get(name).expect("container");
            let body = evaluator
                .container_template_for_image(c, None, &mut sink)
                .await
                .expect("container")
                .body;
            let sha256 = hex::encode(Sha256::digest(value.as_bytes()));
            assert!(
                body.contains(&format!("\"ORIGIN_VERIFY_SHA256\": \"{sha256}\"")),
                "{name}: {body}"
            );
        }
        assert!(sink.0.is_empty(), "{:?}", sink.stderr());
    }
}
