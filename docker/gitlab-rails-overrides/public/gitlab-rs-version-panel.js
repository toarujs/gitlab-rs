(function () {
  'use strict';

  function renderPanel() {
    var mount = document.getElementById('js-gitlab-rs-version-panel');
    if (!mount || mount.dataset.loaded === '1') {
      return;
    }
    mount.dataset.loaded = '1';

    var panel = document.createElement('section');
    panel.className = 'gl-card';
    panel.innerHTML =
      '<div class="gl-card-header"><h3 class="gl-card-title">系统版本</h3></div>' +
      '<div class="gl-card-body"><p class="gl-text-secondary">正在读取真实版本...</p></div>';
    mount.appendChild(panel);

    fetch(window.gitlabRsVersionEndpoint || '/api/v4/admin/gitlab_rs/version', {
      method: 'GET',
      credentials: 'same-origin',
      headers: { 'Accept': 'application/json' }
    }).then(function (response) {
      if (!response.ok) {
        throw new Error('HTTP ' + response.status);
      }
      return response.json();
    }).then(function (data) {
      var rows = [
        ['GitLab', data.gitlab_version || '-'],
        ['Revision', data.gitlab_revision || '-'],
        ['KAS', data.kas_version || '-'],
        ['Workhorse', data.workhorse_version || '-'],
        ['Workhorse SHA', data.workhorse_git_sha || '-'],
        ['Build time', data.build_time || '-'],
        ['Alert mode', data.mode || '-']
      ];
      var dl = document.createElement('dl');
      dl.className = 'gl-grid gl-grid-cols-[minmax(8rem,12rem)_1fr] gl-gap-2';
      rows.forEach(function (row) {
        var dt = document.createElement('dt');
        dt.className = 'gl-font-bold gl-text-secondary';
        dt.textContent = row[0];
        var dd = document.createElement('dd');
        dd.className = 'gl-break-all';
        dd.textContent = row[1];
        dl.appendChild(dt);
        dl.appendChild(dd);
      });
      var body = panel.querySelector('.gl-card-body');
      body.innerHTML = '';
      body.appendChild(dl);
    }).catch(function () {
      var body = panel.querySelector('.gl-card-body');
      body.textContent = '仅管理员可查看系统真实版本。';
    });
  }

  function schedule() {
    if (document.getElementById('js-gitlab-rs-version-panel')) {
      renderPanel();
      return;
    }
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', schedule);
  } else {
    schedule();
  }
  document.addEventListener('turbo:load', schedule);
})();
