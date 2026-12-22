# frozen_string_literal: true

# gitlab-rs overlay: show the real instance version only to signed-in admins.
# The browser calls Workhorse's dedicated admin endpoint with same-origin auth.

Rails.application.config.to_prepare do
  PageLayoutHelper.module_eval do
    def gitlab_rs_version_panel
      return unless current_user&.admin?

      javascript_tag(raw(
        "window.gitlabRsVersionEndpoint = '/api/v4/admin/gitlab_rs/version';"
      ), nonce: content_security_policy_nonce) +
        content_tag(:div, '', id: 'js-gitlab-rs-version-panel', class: 'gl-mt-4') +
        javascript_tag(raw(File.read(Rails.root.join('public/gitlab-rs-version-panel.js'))), nonce: content_security_policy_nonce)
    end
  end
end
