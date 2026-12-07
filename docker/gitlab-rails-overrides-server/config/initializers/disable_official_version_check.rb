# frozen_string_literal: true

# gitlab-rs: hard-disable GitLab Version Check and upstream update /
# security-patch notifications.
#
# CE 19.3 removed the top-level ::VersionCheck class, so the old
# `VersionCheck.prepend(...)` (still correct for 19.3.1) became a no-op here.
# The live UI gate is VersionCheckHelper#show_version_check?, and the outbound
# check runs in Gitlab::Version::VersionCheckCronWorker. Override both at the
# source so a fresh or migrated instance never surfaces an upstream update
# notice, independent of ApplicationSetting or cached version-check data.

Rails.application.config.to_prepare do
  begin
    VersionCheckHelper.module_eval do
      def show_version_check?
        false
      end

      def gitlab_version_check
        nil
      end

      def show_security_patch_upgrade_alert?
        false
      end
    end
  rescue StandardError => e
    warn "gitlab-rs: disable version check helper failed: #{e.class}: #{e.message}"
  end

  begin
    Gitlab::Version::VersionCheckCronWorker.class_eval do
      def perform(*)
        nil
      end
    end
  rescue StandardError => e
    warn "gitlab-rs: disable version check cron failed: #{e.class}: #{e.message}"
  end

  begin
    Rails.cache.delete('version_check')
  rescue StandardError
    nil
  end
end
