# frozen_string_literal: true

# gitlab-rs: reconstruct CE 19.3.2+ commits/files file.path handling
# (CVE-2026-85706 class) and cap untrusted CI regex length
# (CVE-2026-89078 / 93577 class). Org-mode highlighting is served as
# escaped plaintext (CVE-2026-110264 class) until CE 19.3.6+ Ruby/Onigmo.
# CVE-2026-151084: harden Rails ExifTool argv (Struct=0, path --) until
# CE 19.6.4 / exiftool 13.68. Rust Workhorse does not exec exiftool.

module GitlabRsUploadedFilePathGuard
  ALLOWED_PREFIXES = %w[
    /var/opt/gitlab/gitlab-rails/shared
    /var/opt/gitlab/gitlab-rails/tmp
    /opt/gitlab/embedded/service/gitlab-rails/tmp
    /opt/gitlab/embedded/service/gitlab-rails/public/uploads/tmp
  ].freeze

  def from_params(*args, **kwargs)
    params = args.first
    path = extract_upload_path(params)
    gitlab_rs_assert_upload_path!(path) if path
    super
  end

  private

  def extract_upload_path(params)
    return unless params.respond_to?(:[])

    params['path'] || params[:path] || params['file.path'] || params[:'file.path']
  end

  def gitlab_rs_assert_upload_path!(path)
    full = File.expand_path(path.to_s)
    allowed = ALLOWED_PREFIXES.any? { |prefix| full == prefix || full.start_with?("#{prefix}/") }
    return if allowed

    # A new workhorse upload destination that is not yet whitelisted lands here
    # and previously failed with a bare "upload path is not allowed". Include the
    # rejected path plus an actionable marker so the failure is greppable.
    raise ArgumentError,
          "gitlab-rs upload guard [UPLOAD_PATH_NOT_ALLOWED]: #{full.inspect} is outside " \
          "ALLOWED_PREFIXES; add its prefix to gitlab_rs_cve_guards.rb if this is a " \
          'legitimate workhorse upload destination'
  end
end

module GitlabRsUntrustedRegexpGuard
  MAX_BYTES = 4096

  def initialize(pattern, ...)
    raise RegexpError, 'regular expression is too long' if pattern.to_s.bytesize > MAX_BYTES

    super
  end
end

module GitlabRsOrgHighlightGuard
  def highlight(blob_name, blob_content, language: nil, **kwargs)
    if gitlab_rs_org_blob?(blob_name, language)
      return ERB::Util.html_escape(blob_content.to_s)
    end

    super
  end

  def gitlab_rs_org_blob?(blob_name, language)
    blob_name.to_s.downcase.end_with?('.org') || language.to_s.downcase == 'org'
  end
end

# CVE-2026-151084: tagsFromFile enables Struct by default. Disable it and
# keep the file path after `--` so it cannot be parsed as an option.
# On CE 19.7.0+ the upstream exec_remove_exif! already uses `-api struct=0`
# and adds a gitlab-exif-strip feature-flagged path, so we keep the upstream
# control flow and only harden the argv passed to exiftool.
module GitlabRsExifToolArgGuard
  def exec_remove_exif!(path)
    exif_strip_path = gitlab_exif_strip_path
    return exec_gitlab_exif_strip!(exif_strip_path, path) if exif_strip_path

    prestrip = gitlab_rs_harden_exiftool_argv(['exiftool', '-IPTC=', '-XMP=', path])
    output, status = Gitlab::Popen.popen(prestrip)

    if status != 0
      signature = Gitlab::Sanitizers::Exif::OFFSET_READ_ERROR_SIGNATURE
      unless output.to_s.include?(signature)
        raise "exiftool return code is #{status}: #{output}"
      end

      if defined?(Labkit::Fields)
        logger.warn(
          Labkit::Fields::ERROR_MESSAGE => output,
          Labkit::Fields::LOG_MESSAGE => 'exif prestrip failed, falling back to full strip'
        )
      else
        logger.warn("exif prestrip failed, falling back to full strip: #{output}")
      end
      run_exiftool!(['exiftool', '-all=', path])
    else
      exclude = Gitlab::Sanitizers::Exif::EXCLUDE_PARAMS
      run_exiftool!(['exiftool', '-all=', '-tagsFromFile', '@', *exclude, path])
    end

    raise 'size of file is 0' if File.size(path) == 0

    old_path = "#{path}_original"
    raise 'size of sanitized file is same as original size' if File.size(path) == File.size(old_path)
  end

  def run_exiftool!(cmd)
    argv = gitlab_rs_harden_exiftool_argv(cmd)
    output, status = Gitlab::Popen.popen(argv)
    return if status == 0

    raise "exiftool return code is #{status}: #{output}"
  end

  def gitlab_rs_harden_exiftool_argv(cmd)
    argv = Array(cmd).map(&:to_s)
    raise ArgumentError, 'gitlab-rs exiftool argv empty' if argv.empty?

    binary = File.basename(argv.first)
    unless binary == 'exiftool'
      raise ArgumentError, "gitlab-rs exiftool guard [REFUSING_NON_EXIFTOOL]: #{binary}"
    end

    unless argv.each_cons(2).any? { |flag, value| flag == '-api' && value == 'Struct=0' }
      argv = [argv.first, '-api', 'Struct=0', *argv.drop(1)]
    end

    unless argv.include?('--')
      path = argv.pop
      argv += ['--', path]
    end

    argv
  end
end

def gitlab_rs_disable_rouge_org_lexer!
  return unless defined?(Rouge::Lexers::Org)

  Rouge::Lexers::Org.instance_variable_set(:@filenames, [])
  Rouge::Lexers::Org.instance_variable_set(:@mimetypes, [])
end

Rails.application.config.to_prepare do
  if defined?(UploadedFile) && UploadedFile.respond_to?(:from_params)
    UploadedFile.singleton_class.prepend(GitlabRsUploadedFilePathGuard)
  end

  if defined?(Gitlab::UntrustedRegexp)
    Gitlab::UntrustedRegexp.prepend(GitlabRsUntrustedRegexpGuard)
  end

  if defined?(Gitlab::Highlight) && Gitlab::Highlight.respond_to?(:highlight)
    Gitlab::Highlight.singleton_class.prepend(GitlabRsOrgHighlightGuard)
  end

  if defined?(Gitlab::Sanitizers::Exif)
    Gitlab::Sanitizers::Exif.prepend(GitlabRsExifToolArgGuard)
  end

  gitlab_rs_disable_rouge_org_lexer!
end
