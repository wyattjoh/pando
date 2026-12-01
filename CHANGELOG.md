# Changelog

## [0.4.0](https://github.com/wyattjoh/pando/compare/v0.3.0...v0.4.0) (2026-12-01)


### Features

* **include:** clone ignored directories with copy-on-write ([be18b2f](https://github.com/wyattjoh/pando/commit/be18b2f30f106c168fd36907fec3bfe83493ad15))
* **include:** reflink ignored directories on Linux ([c086481](https://github.com/wyattjoh/pando/commit/c086481515d4f396c609a47bf5c34a113b4d1e08))
* **merge:** reparent children after landing ([a82bf2a](https://github.com/wyattjoh/pando/commit/a82bf2ad9b1ddbd2c61e5954a96e257af4b696d5))
* **merge:** restack topics onto rewritten parents ([65b91bc](https://github.com/wyattjoh/pando/commit/65b91bc33cb5d2a4c1d5a37362a8bdd044e3c838))
* **merge:** support per-invocation target branches ([ba39da3](https://github.com/wyattjoh/pando/commit/ba39da3b4be15778be55c3bae759fa56201cae71))
* **pr:** support per-invocation base branches ([f65e62f](https://github.com/wyattjoh/pando/commit/f65e62f186ca79fa01bdba297eb2a3b695ee6dad))
* **worktree:** record and use topic parent branches ([437c1ac](https://github.com/wyattjoh/pando/commit/437c1acea7fff7704afd81747d90801254408465))
* **worktree:** support explicit new branch start points ([821b74b](https://github.com/wyattjoh/pando/commit/821b74bd453afe3e21b3e679621090d70a4ae2e8))


### Bug Fixes

* address stacked targets review findings ([b525ad6](https://github.com/wyattjoh/pando/commit/b525ad6f056ace1fa4893cf298ebc3ee3fabf1b3))
* **clean:** describe reclaim sizes as upper bounds ([5173da1](https://github.com/wyattjoh/pando/commit/5173da1460319ab320f990d60d33fe211f9f00a1))
* close stacked target publication and recovery gaps ([20ff1be](https://github.com/wyattjoh/pando/commit/20ff1be763131d2c62d866e2fe9c9a981bdba7a3))
* **include:** avoid traversing ignored trees ([2bd7c7c](https://github.com/wyattjoh/pando/commit/2bd7c7cda723810b09b66bd3e835d991cba46af6))
* **include:** compile and clean up Linux reflink clones ([5fc4275](https://github.com/wyattjoh/pando/commit/5fc427532b9bc908a7bd3e659ce9361d31d99a5c))
* **include:** complete copy-on-write review fixes ([6c66ae7](https://github.com/wyattjoh/pando/commit/6c66ae7a496cacc5bac00d6b1a3566ed1e323824))
* **include:** guard cloned directory safeguards ([ee1ef59](https://github.com/wyattjoh/pando/commit/ee1ef59f62e855b51677a102249a47c331ab7294))
* **include:** intersect selectors with ignore rules ([92dbe6a](https://github.com/wyattjoh/pando/commit/92dbe6aba84ce0443455caee2076f2b4c9045b46))
* **include:** publish clones without replacing destinations ([1f943ca](https://github.com/wyattjoh/pando/commit/1f943ca1705b50859b2ca0fdd444524154759c4a))
* **include:** reconcile frontier 2 overlap ([0a959b6](https://github.com/wyattjoh/pando/commit/0a959b6634cd6ea3410536f85ce967ece2d92720))
* **merge:** guard lineage cycles and replay cuts ([2185137](https://github.com/wyattjoh/pando/commit/21851372f333205ea73c9c3db75bc00f494e21fe))
* **merge:** serialize repository lineage updates ([ecf00ae](https://github.com/wyattjoh/pando/commit/ecf00aedae6f3699618e869995e53155f9417335))
* **merge:** verify active restack replay plans ([b8ac0c2](https://github.com/wyattjoh/pando/commit/b8ac0c2911ab46db84d72cc5112433ff495e56e9))
* **merge:** verify restack recovery ([3f56294](https://github.com/wyattjoh/pando/commit/3f56294266a5727fa82777f014c89a3920db5726))
* **pr:** verify the exact remote base before publication ([f98173b](https://github.com/wyattjoh/pando/commit/f98173be8d46fa0966758cc52e70edf4369c2c7c))
* **worktree:** resolve start collisions from observed tracking refs ([7d2cf50](https://github.com/wyattjoh/pando/commit/7d2cf5060ad6a49b4951610dcfc866c133960187))

## [0.3.0](https://github.com/wyattjoh/pando/compare/v0.2.0...v0.3.0) (2026-10-05)


### Features

* **clean:** remove detached worktrees ([f2b4b9a](https://github.com/wyattjoh/pando/commit/f2b4b9a031670c258084e3468fc72fc3be66c9f0))


### Bug Fixes

* **hooks:** always run CI lint checks before commit and push ([072b702](https://github.com/wyattjoh/pando/commit/072b702d0b02292e0ed158724a34af860309de07))
* **tests:** satisfy Clippy empty assertion lint ([eec39d2](https://github.com/wyattjoh/pando/commit/eec39d20ad083b230ce9c71ca5282c103a2d5a08))


### Performance Improvements

* stop running git status in every worktree ([22c7170](https://github.com/wyattjoh/pando/commit/22c7170747d1366274b20ee5ce8627e5bb777340))
* stop running git status in every worktree ([38182bd](https://github.com/wyattjoh/pando/commit/38182bd01562f2fb02a7e0b44635a69cc6cec789))

## [0.2.0](https://github.com/wyattjoh/pando/compare/v0.1.1...v0.2.0) (2026-09-25)


### ⚠ BREAKING CHANGES

* rename the project from worktrees to pando

### Features

* add generated commit support ([34a37db](https://github.com/wyattjoh/pando/commit/34a37db9e55459daf3280cfc8c2c90b1e9a9252d))
* add project lifecycle hooks ([2b0348d](https://github.com/wyattjoh/pando/commit/2b0348d58d4acd734f603d18575fb1a85289d6de))
* add pull request creation workflow ([#2](https://github.com/wyattjoh/pando/issues/2)) ([1706725](https://github.com/wyattjoh/pando/commit/1706725adffa44436faf61f6c3ae0d5598783e21))
* add smart worktree switching and setup hooks ([ef831bf](https://github.com/wyattjoh/pando/commit/ef831bfebd0db4a0d244034e6a364271a9d1d4d1))
* add worktrees CLI and zsh integration ([2b19850](https://github.com/wyattjoh/pando/commit/2b1985020c8241c2a6c1841eb29206174a72cfdb))
* **clean:** add interactive worktree cleanup ([51eef7a](https://github.com/wyattjoh/pando/commit/51eef7a0adf7e4d6f71ce1c3fd6d8d932c4f2d91))
* **commit:** show commit hash ([f458df9](https://github.com/wyattjoh/pando/commit/f458df993c3f85b18a1f8ead9b29f02a3ab24e3e))
* **commit:** show commit progress ([392d260](https://github.com/wyattjoh/pando/commit/392d260361fd436e31d8c3510f7129b0d59d5926))
* **commit:** show generation duration ([66dd558](https://github.com/wyattjoh/pando/commit/66dd558b85e07dac64077c0ead27b2134438f8d4))
* **commit:** style commit subject output ([57d606b](https://github.com/wyattjoh/pando/commit/57d606b16edc07f4f9cd812ef1ebca0e70193954))
* **commit:** support partial commit selection ([45d75ca](https://github.com/wyattjoh/pando/commit/45d75ca27c025ec4d9f87e6137b6f37267535130))
* **completion:** complete branch arguments from git ([aaf6363](https://github.com/wyattjoh/pando/commit/aaf6363925ffb838c47cb80838835983c4203e9c))
* **completion:** complete subcommands and flags in zsh ([292e6d3](https://github.com/wyattjoh/pando/commit/292e6d3b3501aa1fa37896df38f37db2f2a6eafc))
* **config:** allow target-branch in .pando.local.yaml ([#8](https://github.com/wyattjoh/pando/issues/8)) ([1bee12e](https://github.com/wyattjoh/pando/commit/1bee12e10b418edea0381b5c93d403f09bd29e1b))
* **create:** add branch descriptions ([a7637cf](https://github.com/wyattjoh/pando/commit/a7637cfd315ba7e1b54590352a30610f3e3418e4))
* **create:** add unattended worktree creation ([9b68f47](https://github.com/wyattjoh/pando/commit/9b68f47ac83061b9e2e86c62c8de6e09d5e8b3e6))
* **create:** collapse the creation rail and configure the new-branch base ([93cc5d8](https://github.com/wyattjoh/pando/commit/93cc5d8d6463ceb7e24aea1e44ee980abe91d970))
* **create:** execute hook-free plans ([9ad08e4](https://github.com/wyattjoh/pando/commit/9ad08e428dfe649f548842b9721390c0e50e09e8))
* **create:** gate fetch on hook approval ([9fd0f2f](https://github.com/wyattjoh/pando/commit/9fd0f2fa5acf5c618cf572bbae74a80de70b96ac))
* **create:** run setup hooks in plan executor ([99ba828](https://github.com/wyattjoh/pando/commit/99ba828ca7086efed8ccfd5d8c82d38a71a0e554))
* fold yolo changes into squash ([b81dde3](https://github.com/wyattjoh/pando/commit/b81dde35ae0284cfeba34532bd31144c256669c6))
* **get:** add branch slug property ([f32a1bb](https://github.com/wyattjoh/pando/commit/f32a1bb96119ee3cbb5b251f506528e133a080c8))
* **git:** list remote-tracking branches ([50871df](https://github.com/wyattjoh/pando/commit/50871df0c00c1cfabc835f22189fd147c77319c0))
* harden lifecycle and generators ([e8514ff](https://github.com/wyattjoh/pando/commit/e8514ff29e32fa2a62b9acfd214ba9f0b06fc7e7))
* **install:** add guided agent setup ([ba3f3e1](https://github.com/wyattjoh/pando/commit/ba3f3e1879684be0068f9b8f22dfb11907dbf782))
* **install:** add typed protocol adapter ([5c25210](https://github.com/wyattjoh/pando/commit/5c252108032e03ae7a91ccb487c75c470b163956))
* **install:** add wt binary alias ([57f528a](https://github.com/wyattjoh/pando/commit/57f528ab7ca41510411d41d1a27588e5e60f0483))
* **install:** register zsh completion for worktrees and wt ([888ceef](https://github.com/wyattjoh/pando/commit/888ceef2f6096aabdf31d83ddc345c01f8e96c62))
* **json:** add structured command protocol ([aedd516](https://github.com/wyattjoh/pando/commit/aedd516bf1fd4d26e9cd96c3902735c4421c7275))
* **lifecycle:** persist fail-closed journals ([37601d5](https://github.com/wyattjoh/pando/commit/37601d514e9cfabc66ea95537fd2e8e0f9d66ebe))
* **list,switch:** add branch view ([7f91a12](https://github.com/wyattjoh/pando/commit/7f91a12a0eb95f4dd45c5f9c1fd27f2858235a21))
* **list:** add worktree commit sorting ([2c039d7](https://github.com/wyattjoh/pando/commit/2c039d78547342ba07878ead2473d6b66228e83a))
* **merge:** add yolo commit option ([cd770f6](https://github.com/wyattjoh/pando/commit/cd770f63dcbf0047af71d4fde168e3d21228c7f0))
* **merge:** capture bounded diagnostics ([246145a](https://github.com/wyattjoh/pando/commit/246145a2971d3676af52b0a789073378ad9da6d6))
* **merge:** execute clean retained plans ([2de8c86](https://github.com/wyattjoh/pando/commit/2de8c866b45571c3b0f49b1e0bfe358f0f0932b7))
* **merge:** integrate into the worktree that has the target checked out ([#10](https://github.com/wyattjoh/pando/issues/10)) ([f1e9b31](https://github.com/wyattjoh/pando/commit/f1e9b31a1cd026cbd5d435db12508e569463a351)), closes [#5](https://github.com/wyattjoh/pando/issues/5) [#6](https://github.com/wyattjoh/pando/issues/6)
* **merge:** recover interrupted cleanup ([c94dd9b](https://github.com/wyattjoh/pando/commit/c94dd9ba06d86cd77129b3b4a78037847e984c9f))
* **merge:** recover retained rebase failures ([fd40e9b](https://github.com/wyattjoh/pando/commit/fd40e9b18147be80199d33cf95c2d994b77fb9e0))
* **merge:** render Git output in progress rail ([2762e03](https://github.com/wyattjoh/pando/commit/2762e03d83c775bbcb667723a85cb97d09f729f5))
* **merge:** revalidate retained merges ([e496924](https://github.com/wyattjoh/pando/commit/e4969244ca600a893bc62aa3712650cc69ed6929))
* **merge:** show generated squash messages ([7369d30](https://github.com/wyattjoh/pando/commit/7369d30cb7f91a7d81f30a03d13ff0c78c20ec8f))
* **merge:** squash retained topics ([3de7a2c](https://github.com/wyattjoh/pando/commit/3de7a2cdcd850b29252d93f047136019f58ba2b8))
* **merge:** squash topics by default ([bb6379d](https://github.com/wyattjoh/pando/commit/bb6379d7454fc35308a73f8feb4f6c039b69e49f))
* **merge:** support in-place merges ([92a9a35](https://github.com/wyattjoh/pando/commit/92a9a354f8e39dd9caf28ef6e6be0895671095de))
* **merge:** support in-place primary merges ([2c86174](https://github.com/wyattjoh/pando/commit/2c86174618af8fad040073efa3b1b929709d6aee))
* **plan:** centralize fetch resolution ([e91af7c](https://github.com/wyattjoh/pando/commit/e91af7cac319b13efe9deb3dd75cf3207d9783fe))
* **pr:** adapt outcomes to v1 protocol ([27320c6](https://github.com/wyattjoh/pando/commit/27320c6f6df34f0174d3a5966e92aa22cd57bb6d))
* **protocol:** add typed response adapter ([3aa0b2c](https://github.com/wyattjoh/pando/commit/3aa0b2cb4dc70ea13b98c87ce480253a5f0e610e))
* **protocol:** share read-only query contracts ([ec3996a](https://github.com/wyattjoh/pando/commit/ec3996af172f6c1cbd0b2c4cb6b4d541aa414bc0))
* **pr:** support Tea forge providers ([2c11ea6](https://github.com/wyattjoh/pando/commit/2c11ea6d49d352c0121786ae44bd8460ff4e6f9d))
* **remove:** report progress and size while deleting worktrees ([42f20e4](https://github.com/wyattjoh/pando/commit/42f20e44d614d1a37e49e44b7c5de758dc0bf0e5))
* **render:** abbreviate repeated paths ([22267ca](https://github.com/wyattjoh/pando/commit/22267ca45b1cbade0c5bf4259820d0dae63821f9))
* resume interrupted squash collapse ([eb2efd5](https://github.com/wyattjoh/pando/commit/eb2efd55cf16d6a940d37e9513c5794268ed9bd2))
* show commit output in Cliclack ([0e2f3f9](https://github.com/wyattjoh/pando/commit/0e2f3f9cf9a27d475b73d8b64b4f2f0777d46ce1))
* show commit progress feedback ([37bdfed](https://github.com/wyattjoh/pando/commit/37bdfed3c4d6e09d2635f9ffa61527bd98b34580))
* **skill:** add Cliclack style guide ([26b765c](https://github.com/wyattjoh/pando/commit/26b765c7179d8c6488d1b210c3501b11ba841447))
* **squash:** bind collapse to checkpoints ([672e2de](https://github.com/wyattjoh/pando/commit/672e2dec731f32c17399a6701ecb8de7a01c27db))
* **trust:** report hook approval details ([0eed9d2](https://github.com/wyattjoh/pando/commit/0eed9d28c8f50343da48ca582d10da23bb639b12))
* **ui:** align terminal presentation theme ([affda59](https://github.com/wyattjoh/pando/commit/affda59483353e292a440915ced1b2e45f6ec6a7))
* **ui:** polish worktree picker output ([4b9b79e](https://github.com/wyattjoh/pando/commit/4b9b79e7c2cd07fff9e7561336ad190a351f80de))
* **worktrees:** copy .worktreeinclude files into new worktrees ([#12](https://github.com/wyattjoh/pando/issues/12)) ([7e6d156](https://github.com/wyattjoh/pando/commit/7e6d156aa1e0a5243681a76efe24fd71c13dab0f))


### Bug Fixes

* **clean:** use one row glyph and put the cursor on the rail ([cbd6aee](https://github.com/wyattjoh/pando/commit/cbd6aeeaeb4f6d29f1cb05fdb881d1cc1467d334))
* **commit:** align streamed hook output ([e829f7f](https://github.com/wyattjoh/pando/commit/e829f7f2a517bab11b898f5b59cb26e00eb165c2))
* **commit:** clear successful hook output ([49a9053](https://github.com/wyattjoh/pando/commit/49a905372608cf6e1a2bf517f71df7df122ad25b))
* **commit:** render hook output ([3e3a3ee](https://github.com/wyattjoh/pando/commit/3e3a3eea23ecaf1bbd2600feedda4afb8cc4bc2c))
* **commit:** show commit creation progress ([2ce6855](https://github.com/wyattjoh/pando/commit/2ce685558bed8a933a8e2e94dc07756ebcfe3725))
* **commit:** show generation progress ([ccb3636](https://github.com/wyattjoh/pando/commit/ccb3636678de4cf0cbc8992d8d95195a4f8b6f10))
* **commit:** show generation status once ([ec7396b](https://github.com/wyattjoh/pando/commit/ec7396bde719f20e20e9f3b1d6617f0ef589854a))
* **commit:** stream hook output live ([9041a00](https://github.com/wyattjoh/pando/commit/9041a00a81438bf73ef77b58b26cbbfb9d02be4e))
* **commit:** time pre-commit hooks ([cb2471c](https://github.com/wyattjoh/pando/commit/cb2471cc00e42d7fa6565809791e0faaf76f4463))
* **commit:** trim git output margins ([c480d18](https://github.com/wyattjoh/pando/commit/c480d18c25311752e4f8f3368ba0c3d3f5f6c172))
* **completion:** resolve remote branches by short name, harden completion trigger ([711c41a](https://github.com/wyattjoh/pando/commit/711c41a797b168aa98135f730f16ee82d10afdf7))
* **create:** stream post-create hook output ([79def69](https://github.com/wyattjoh/pando/commit/79def699c1c6e37156b44202f98aae5426a855e3))
* **get:** keep query output on stdout ([9cb2172](https://github.com/wyattjoh/pando/commit/9cb2172b5d43429abab55e1ac59de37bc6407cd8))
* **git:** preserve failed batch diagnostics ([c8d0a5e](https://github.com/wyattjoh/pando/commit/c8d0a5e3b9af9da6fac484db1ac10795f6725ffe))
* **hash:** encode digests consistently ([2748fbb](https://github.com/wyattjoh/pando/commit/2748fbb5ed6a9bd5a518958527630222ed9c2713))
* **install:** keep the dispatcher out of the completion namespace ([2a17224](https://github.com/wyattjoh/pando/commit/2a172247bf23cc2dccbb1bf0779c140c2465188a))
* **install:** preserve guided command on failure ([3584e70](https://github.com/wyattjoh/pando/commit/3584e705bb751e3592c98efffa0423703c987549))
* **json:** preserve hook diagnostics ([3c2b043](https://github.com/wyattjoh/pando/commit/3c2b0432052b6178cbf7b92020c74c9753c0aebb))
* **list:** abbreviate home paths ([c84a5b9](https://github.com/wyattjoh/pando/commit/c84a5b9173debe89d2f83aecfa62c8323a509742))
* make Linux and Nix validation portable ([3f17fb3](https://github.com/wyattjoh/pando/commit/3f17fb391e5c361f13a738e11597f326c9315c14))
* **merge:** execute JSON lifecycle in process ([8b87b91](https://github.com/wyattjoh/pando/commit/8b87b91157356c3e95e194b9f5e2867fcf0a8f54))
* **merge:** preflight hook approval ([1aad4f6](https://github.com/wyattjoh/pando/commit/1aad4f696f95b917472631fa2259686ec1ebc585))
* **merge:** report .pando.local.yaml as the local target source ([#11](https://github.com/wyattjoh/pando/issues/11)) ([f1bbe91](https://github.com/wyattjoh/pando/commit/f1bbe913a6775a6114c2404fff9c7fb80b2b40cd))
* **picker:** align choice columns ([839ed66](https://github.com/wyattjoh/pando/commit/839ed669050a35c93abfad09dbf52bbb3d1124c5))
* **picker:** align column headers ([b2c957c](https://github.com/wyattjoh/pando/commit/b2c957c56d9378751e9f209a49eb42d956bf05d8))
* **protocol:** constrain generated schemas ([46e432a](https://github.com/wyattjoh/pando/commit/46e432a2e26c79ba09f3569d5aebbd862b2b9e74))
* **remove:** preflight hook approvals ([f0dd68c](https://github.com/wyattjoh/pando/commit/f0dd68c4457718b4b09e930264ef0013dc354e0d))
* **remove:** preserve hook diagnostics ([300b2df](https://github.com/wyattjoh/pando/commit/300b2df50e508363ee529d2c7b644e2bf93f7ce8))
* restore Rust 1.85 MSRV by removing let chains ([9fdc0f2](https://github.com/wyattjoh/pando/commit/9fdc0f25ffcbc6a41385083efe40d3e2f46c6adf))
* satisfy latest Clippy match-arm lint ([f1bba0e](https://github.com/wyattjoh/pando/commit/f1bba0e9b8f34f0731ff764d7ac37a539abdd680))
* **shell:** pass through help flags ([3b13e28](https://github.com/wyattjoh/pando/commit/3b13e28b308b1ef86cbccf4e3f8d4c2b2a3c71eb))
* **switch:** drop the outro when nothing was reported ([1da43bc](https://github.com/wyattjoh/pando/commit/1da43bc56519fd8f56d25a0c08375319e0b283f7))
* **trust:** unify hook approval status ([c579bbd](https://github.com/wyattjoh/pando/commit/c579bbdb11def5c53c269395afab74777a56b55d))
* **ui:** conform interactive terminal flows ([cb1d97a](https://github.com/wyattjoh/pando/commit/cb1d97a436603e1d0d66f0d267611d63f0ede70e))


### Code Refactoring

* rename the project from worktrees to pando ([572df74](https://github.com/wyattjoh/pando/commit/572df74b0bc6d97a9736957484627dbc84194185))
