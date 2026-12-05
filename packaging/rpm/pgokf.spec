# pgokf.spec -- RPM spec for the pgokf PostgreSQL extension (RHEL / Fedora).
#
# Follows the PGDG per-major packaging convention: one binary package per
# PostgreSQL major, named  pgokf_NN  and installed under the versioned PGDG
# tree  /usr/pgsql-NN.  The major is selected at build time:
#
#   rpmbuild -ba packaging/rpm/pgokf.spec --define 'pgmajorversion 16'
#
# (or pass it to mock / koji the same way). It defaults to 18.
#
# Layout produced -- identical artifacts to the .deb, only the prefix differs:
#   %{pginstdir}/lib/pgokf.so
#   %{pginstdir}/share/extension/pgokf.control
#   %{pginstdir}/share/extension/pgokf--%{version}.sql
#   %{pginstdir}/share/extension/pgokf--<from>--<to>.sql   (upgrade scripts)
#
# Like every other format, the build delegates the filesystem image entirely
# to `cargo pgrx package`, whose output tree mirrors the target root; %install
# is a single copy of that tree into the buildroot (see docs/packaging.md).

%{!?pgmajorversion: %global pgmajorversion 18}
%global pginstdir     /usr/pgsql-%{pgmajorversion}
%global sname         pgokf
%global cargo_pgrx_version 0.19.2

# pgrx ships a prebuilt cdylib; skip the debuginfo/ELF post-processing that
# assumes a distro-standard build, and do not let rpmbuild strip the .so.
%global debug_package %{nil}
%global __strip       /bin/true

Name:           %{sname}_%{pgmajorversion}
# Keep in lockstep with default_version in crates/extension/pgokf.control, the
# single source of truth for the extension version. build-deb.sh and the Docker
# job read that file directly; a spec is parsed before Source0 is unpacked, so
# this one cannot -- bump it by hand with every release.
Version:        0.8.0
Release:        1%{?dist}
Summary:        Materialized PostgreSQL catalog for Open Knowledge Format bundles

License:        AGPL-3.0-only
URL:            https://github.com/LogicOcean/pgokf
Source0:        %{sname}-%{version}.tar.gz

BuildRequires:  postgresql%{pgmajorversion}-devel
BuildRequires:  cargo
BuildRequires:  rust >= 1.96
BuildRequires:  clang
BuildRequires:  gcc
BuildRequires:  pkgconfig

Requires:       postgresql%{pgmajorversion}-server
Requires(post): postgresql%{pgmajorversion}-server

%description
pgokf materializes Open Knowledge Format (OKF) bundles -- directories of
UTF-8 Markdown concept documents with YAML frontmatter -- into a
transactional, queryable PostgreSQL catalog with native full-text search and
link-graph traversal. The on-disk bundle remains the portable source of
truth; PostgreSQL becomes a projection optimized for metadata queries.

This package is built for PostgreSQL %{pgmajorversion}. After installation,
run "CREATE EXTENSION pgokf;" in a database on a PostgreSQL %{pgmajorversion}
cluster.

%prep
%setup -q -n %{sname}-%{version}

%build
# cargo-pgrx is the build driver; install it into a build-local root so the
# build never mutates the invoking user's ~/.cargo (reproducible under mock).
export PATH="%{_builddir}/cargo-pgrx-bin/bin:${PATH}"
export CARGO_HOME="%{_builddir}/.cargo"
cargo install cargo-pgrx --version %{cargo_pgrx_version} --locked \
    --root "%{_builddir}/cargo-pgrx-bin"
cargo pgrx init --pg%{pgmajorversion}=%{pginstdir}/bin/pg_config

cd crates/extension
# --no-default-features pins the build to exactly one pgNN feature.
cargo pgrx package \
    --no-default-features --features pg%{pgmajorversion} \
    --pg-config %{pginstdir}/bin/pg_config

%install
rm -rf %{buildroot}
# The pgrx output tree already mirrors the target root under
# target/release/%{sname}-pg%{pgmajorversion}/usr/pgsql-NN/... , so the entire
# install is one verbatim copy into the buildroot.
cp -a target/release/%{sname}-pg%{pgmajorversion}/. %{buildroot}/

%files
# COMM-LICENSE.md section 5 promises commercial licensees a third-party notices
# file with each release; %license installs both into the standard licence dir.
%license LICENSE
%license THIRD-PARTY-NOTICES.txt
%{pginstdir}/lib/%{sname}.so
%{pginstdir}/share/extension/%{sname}.control
%{pginstdir}/share/extension/%{sname}--%{version}.sql
# All upgrade scripts shipped in crates/extension/sql/ (pgokf--<from>--<to>.sql)
# are copied verbatim by `cargo pgrx package`; glob them so the file list does
# not have to be edited every time a new migration is added.
%{pginstdir}/share/extension/%{sname}--*--*.sql

%changelog
* Sat Dec 05 2026 David Saroka <david.saroka@gmail.com> - 0.8.0-1
- Enterprise hardening across extension and companions, Azure Container Apps SSO pack, and OpenSpec integration.

* Fri Nov 20 2026 David Saroka <david.saroka@gmail.com> - 0.7.0-1
- Share one pooled connection lifecycle; pgokf-mcp reconnects instead of exiting.

* Fri Nov 13 2026 David Saroka <david.saroka@gmail.com> - 0.6.0-1
- Add the receiver for Confluence events pushed by the pgokf Forge app.

* Wed Nov 11 2026 David Saroka <david.saroka@gmail.com> - 0.5.0-1
- Add the Confluence Cloud ingestion companion; --tls now requires TLS.

* Sun Nov 08 2026 David Saroka <david.saroka@gmail.com> - 0.4.0-1
- Finalize the MCP 0.4 source and preserve the additive dev3-to-stable upgrade.

* Tue Sep 22 2026 David Saroka <david.saroka@gmail.com> - 0.3.1-1
- Recover unpublished 0.3.0; stable PostgreSQL 15-18, PG19 Beta 3 CI only.

* Tue Sep 22 2026 David Saroka <david.saroka@gmail.com> - 0.3.0-1
- Release 0.3.1: generic producer capabilities - catalog generations and
  publication fences, bundle/concept freshness with transitive dependency
  invalidation, the durable catalog-change outbox (pgokf_dispatcher role),
  generation-bound typed relationships, embedding provenance with a
  compare-and-set setter, freshness-aware search and workspace plugins,
  refresh-cadence and repository-registry controls on the web admin page.
  Upgrade chain pgokf--0.2.0--0.3.0-dev.sql through
  pgokf--0.3.0-dev3--0.3.0.sql and pgokf--0.3.0--0.3.1.sql; additive and data-preserving.

* Tue Sep 08 2026 David Saroka <david.saroka@gmail.com> - 0.2.0-1
- Release 0.2.0: Agent Skills packages (SKILL.md with scripts/, references/,
  assets/) are catalog content: virtual Skill/Script/Reference concepts, exact
  bytes in pgokf.skills / pgokf.scripts / pgokf.reference_documents, package
  membership edges, and the audited readers get_skill / get_script /
  get_reference. Upgrade script pgokf--0.1.16--0.2.0.sql adds the tables,
  types, functions, and the widened access-log operation check.

* Sat Sep 05 2026 David Saroka <david.saroka@gmail.com> - 0.1.16-1
- Release 0.1.16: require_tenant policy key (deny-by-default tenancy on
  demand), pgokf.tenant_required(), tenant scope for every companion.
  Upgrade script pgokf--0.1.15--0.1.16.sql rewrites the RLS policies in place.

* Sat Sep 05 2026 David Saroka <david.saroka@gmail.com> - 0.1.15-1
- Release 0.1.15: BM25 provider selection (bm25_provider policy key) adds Tiger
  Data pg_textsearch as a PostgreSQL-licensed BM25 provider on PostgreSQL 17
  and 18. Upgrade script pgokf--0.1.14--0.1.15.sql adds the column.

* Fri Sep 04 2026 David Saroka <david.saroka@gmail.com> - 0.1.14-1
- Release 0.1.14: logical backups now carry the catalog (every pgokf table and
  sequence is registered with pg_extension_config_dump; a restore-safe upsert
  trigger on the singleton policy table). Upgrade script
  pgokf--0.1.13--0.1.14.sql adds both; no existing row is touched.

* Sat Aug 29 2026 David Saroka <david.saroka@gmail.com> - 0.1.13-1
- Release 0.1.13: audited security and bugfix remediation. The in-database SQL
  surface is unchanged from 0.1.12; loading the new shared library is what
  activates the corrected code paths.
- Upgrade scripts through pgokf--0.1.12--0.1.13.sql ship via the existing glob.

* Thu Aug 27 2026 David Saroka <david.saroka@gmail.com> - 0.1.3-1
- Release 0.1.3: version coherence across all packaging formats.
- Ship extension upgrade scripts (0.1.0->0.1.1->0.1.2->0.1.3) via glob.

* Thu Aug 27 2026 David Saroka <david.saroka@gmail.com> - 0.1.0-1
- Initial RPM packaging of pgokf for PostgreSQL 15-19.
