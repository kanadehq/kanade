import { useEffect } from 'react';
import { MemoryRouter } from 'react-router-dom';

import i18n from '@/i18n';
import { AuthProvider, useAuth } from '@/lib/auth';
import { AgentInstall } from './AgentInstall';

function InstallPage() {
  const { role, refresh } = useAuth();
  return (
    <div className="p-4">
      <output aria-label="Resolved role">{role}</output>
      <button type="button" onClick={() => void refresh()}>Refresh identity</button>
      <AgentInstall />
    </div>
  );
}

export function AgentInstallHost() {
  useEffect(() => { void i18n.changeLanguage('en'); }, []);
  return (
    <MemoryRouter initialEntries={['/agent-install']}>
      <AuthProvider>
        <InstallPage />
      </AuthProvider>
    </MemoryRouter>
  );
}
