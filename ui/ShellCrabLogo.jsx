import React from 'react';

export function ShellCrabLogo({ size = 24, className = '' }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 64 64"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      className={className}
      aria-hidden="true"
    >
      {/* Left crab claw */}
      <path
        d="M16 32C10.5 31 6.5 26 7 20C7.4 15.2 10.6 11.8 14 11C13.1 14.5 13.8 17.8 16.5 19.6C16.8 16.4 18.6 14 21 13.2C22.4 17.2 21.8 22.8 18.2 26.8"
        fill="#FF6E4A"
      />
      <path
        d="M17.5 34.5C13.5 34.5 11.5 32.8 10.5 30"
        stroke="#FF6E4A"
        strokeWidth="3.6"
        strokeLinecap="round"
      />

      {/* Right crab claw */}
      <path
        d="M48 32C53.5 31 57.5 26 57 20C56.6 15.2 53.4 11.8 50 11C50.9 14.5 50.2 17.8 47.5 19.6C47.2 16.4 45.4 14 43 13.2C41.6 17.2 42.2 22.8 45.8 26.8"
        fill="#FF6E4A"
      />
      <path
        d="M46.5 34.5C50.5 34.5 52.5 32.8 53.5 30"
        stroke="#FF6E4A"
        strokeWidth="3.6"
        strokeLinecap="round"
      />

      {/* Crab legs (left & right) */}
      <path
        d="M17 40L9.5 43.5L7 49M18 45L11.5 50L10.5 55.5"
        stroke="#FF6E4A"
        strokeWidth="3.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M47 40L54.5 43.5L57 49M46 45L52.5 50L53.5 55.5"
        stroke="#FF6E4A"
        strokeWidth="3.2"
        strokeLinecap="round"
        strokeLinejoin="round"
      />

      {/* Crab eye stalks above monitor */}
      <path d="M24 20V14.5M40 20V14.5" stroke="#FF6E4A" strokeWidth="3.2" strokeLinecap="round" />
      <circle cx="24" cy="12.5" r="3.6" fill="#FF8768" />
      <circle cx="40" cy="12.5" r="3.6" fill="#FF8768" />
      <circle cx="24" cy="12.5" r="1.5" fill="#121829" />
      <circle cx="40" cy="12.5" r="1.5" fill="#121829" />

      {/* Computer monitor shell */}
      <rect x="16" y="19" width="32" height="27" rx="6" fill="#FF6E4A" />
      <rect x="19" y="22" width="26" height="20" rx="3.5" fill="#131B2E" />

      {/* Terminal prompt >_ inside screen */}
      <path
        d="M24.5 28L30 32L24.5 36"
        stroke="#60D6A0"
        strokeWidth="2.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M32.5 36H39.5"
        stroke="#88AAFF"
        strokeWidth="2.8"
        strokeLinecap="round"
      />

      {/* Monitor stand */}
      <path d="M28 46V51M36 46V51" stroke="#FF6E4A" strokeWidth="3.2" strokeLinecap="round" />
      <path d="M23 52.5H41" stroke="#FF8768" strokeWidth="3.4" strokeLinecap="round" />
    </svg>
  );
}
